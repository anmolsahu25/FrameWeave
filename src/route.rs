//! Pure decision logic: given a session and an app, which ways of running it exist, best first?
use crate::{app::{App, Kind, Speaks, Toolkit}, session::{Protocol, Session}};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    /// The app already speaks the session's protocol
    Native,
    /// X11 app on Wayland through the Xwayland the desktop provides
    HostXwayland,
    /// X11 app on Wayland with its own X server, so other X11 apps cannot watch it
    PrivateXwayland,
    /// Wayland app on X11 through FrameWeave's own translator
    Bridge,
    /// Windows app through Wine
    Wine,
    /// Windows app through Wine's own Wayland driver (Wine 10 or newer)
    WineWayland,
    /// Windows app inside a Bottles bottle
    Bottles,
}

#[derive(Debug, Clone, Serialize)]
pub struct Route { pub backend: Backend, pub target: Protocol, pub reason: &'static str }

pub struct Options<'a> { pub isolate: bool, pub bottle: Option<&'a str> }

pub fn routes(s: &Session, a: &App, o: &Options) -> Vec<Route> {
    let mut out = vec![];
    let mut add = |backend, target, reason| out.push(Route { backend, target, reason });
    if s.protocol == Protocol::None { return out; }
    let wl = s.protocol == Protocol::Wayland;
    let private = wl && s.has("xwayland-satellite") && s.has("Xwayland");
    let shared = wl && s.x11_display.is_some();

    if a.kind == Kind::Windows {
        if o.bottle.is_some() && (s.has("bottles-cli") || s.has("flatpak")) {
            add(Backend::Bottles, s.protocol, "a bottle was named");
        }
        if s.has("wine") && !(o.isolate && wl) && (!wl || shared) {
            add(Backend::Wine, Protocol::X11, "Wine's X11 driver is its most complete one");
        }
        if s.has("wine") && wl { add(Backend::WineWayland, Protocol::Wayland, "no X server involved; needs Wine 10 or newer"); }
        return out;
    }

    let can = |p: Protocol| matches!((a.speaks, p), (Speaks::Both | Speaks::Unknown, _) | (Speaks::X11, Protocol::X11) | (Speaks::Wayland, Protocol::Wayland));
    if can(s.protocol) { add(Backend::Native, s.protocol, "speaks this session's protocol already"); }
    if wl && can(Protocol::X11) {
        if private && o.isolate { add(Backend::PrivateXwayland, Protocol::X11, "own X server: other X11 apps cannot read its input"); }
        // Never silently downgrade a request for isolation to the shared server.
        if shared && !o.isolate { add(Backend::HostXwayland, Protocol::X11, "the desktop's shared Xwayland"); }
        if private && !o.isolate { add(Backend::PrivateXwayland, Protocol::X11, "own X server through xwayland-satellite"); }
    }
    if !wl && can(Protocol::Wayland) { add(Backend::Bridge, Protocol::Wayland, "translated to X11 by FrameWeave"); }
    out
}

/// Environment and extra arguments that make a toolkit choose the target protocol.
pub fn steer(a: &App, target: Protocol) -> (Vec<(&'static str, &'static str)>, Vec<String>) {
    let wl = target == Protocol::Wayland;
    // Set for every app, since a script or AppImage may hide any toolkit.
    let env = vec![
        ("GDK_BACKEND", if wl { "wayland" } else { "x11" }),
        ("QT_QPA_PLATFORM", if wl { "wayland" } else { "xcb" }),
        ("SDL_VIDEODRIVER", if wl { "wayland" } else { "x11" }),
        ("ELECTRON_OZONE_PLATFORM_HINT", if wl { "wayland" } else { "x11" }),
        ("MOZ_ENABLE_WAYLAND", if wl { "1" } else { "0" }),
        ("XDG_SESSION_TYPE", if wl { "wayland" } else { "x11" }),
    ];
    let args = if a.toolkits.contains(&Toolkit::Electron) { vec![format!("--ozone-platform={}", if wl { "wayland" } else { "x11" })] } else { vec![] };
    (env, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn session(protocol: Protocol, x11: bool, tools: &[&str]) -> Session {
        Session { protocol, desktop: None, login_manager: None, wayland_display: None, x11_display: x11.then(|| ":0".into()),
            installed_sessions: vec![], tools: tools.iter().map(|t| (t.to_string(), t.into())).collect() }
    }
    fn app(kind: Kind, speaks: Speaks) -> App {
        App { path: "/x".into(), args: vec![], kind, toolkits: Default::default(), speaks, why: String::new() }
    }
    fn pick(s: &Session, a: &App, isolate: bool, bottle: Option<&str>) -> Vec<Backend> {
        routes(s, a, &Options { isolate, bottle }).into_iter().map(|r| r.backend).collect()
    }
    use Backend::*;
    #[test]
    fn linux_apps() {
        let x = session(Protocol::X11, true, &[]);
        let w = session(Protocol::Wayland, true, &["Xwayland", "xwayland-satellite"]);
        assert_eq!(pick(&x, &app(Kind::Elf, Speaks::X11), false, None), [Native]);
        assert_eq!(pick(&x, &app(Kind::Elf, Speaks::Wayland), false, None), [Bridge]);
        assert_eq!(pick(&x, &app(Kind::Elf, Speaks::Both), false, None), [Native, Bridge]);
        assert_eq!(pick(&w, &app(Kind::Elf, Speaks::Wayland), false, None), [Native]);
        assert_eq!(pick(&w, &app(Kind::Elf, Speaks::X11), false, None), [HostXwayland, PrivateXwayland]);
    }
    #[test]
    fn isolation_never_falls_back_to_the_shared_server() {
        let full = session(Protocol::Wayland, true, &["Xwayland", "xwayland-satellite", "wine"]);
        let bare = session(Protocol::Wayland, true, &[]);
        assert_eq!(pick(&full, &app(Kind::Elf, Speaks::X11), true, None), [PrivateXwayland]);
        assert!(pick(&bare, &app(Kind::Elf, Speaks::X11), true, None).is_empty());
        assert_eq!(pick(&full, &app(Kind::Windows, Speaks::Unknown), true, None), [WineWayland]);
    }
    #[test]
    fn windows_apps() {
        let w = session(Protocol::Wayland, true, &["wine", "bottles-cli"]);
        let exe = app(Kind::Windows, Speaks::Unknown);
        assert_eq!(pick(&w, &exe, false, None), [Wine, WineWayland]);
        assert_eq!(pick(&w, &exe, false, Some("games")), [Bottles, Wine, WineWayland]);
        assert!(pick(&session(Protocol::X11, true, &[]), &exe, false, None).is_empty());
    }
}
