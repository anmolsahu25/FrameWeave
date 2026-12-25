//! What is this machine running? Display protocol, desktop, login manager, available tools.
use serde::Serialize;
use std::{collections::BTreeMap, env, fs, path::{Path, PathBuf}};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol { X11, Wayland, None }

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub protocol: Protocol,
    pub desktop: Option<String>,
    /// SDDM, GDM, LightDM... It starts the session; apps never talk to it.
    pub login_manager: Option<String>,
    pub wayland_display: Option<String>,
    /// On Wayland, a set DISPLAY means the host already provides Xwayland.
    pub x11_display: Option<String>,
    pub installed_sessions: Vec<String>,
    pub tools: BTreeMap<String, PathBuf>,
}

const TOOLS: &[&str] = &["Xwayland", "xwayland-satellite", "wine", "bottles-cli", "flatpak"];
const LOGIN_MANAGERS: &[&str] = &["sddm", "plasmalogin", "gdm", "gdm3", "lightdm", "lxdm", "ly", "greetd", "slim", "xdm"];

impl Session {
    pub fn detect() -> Self {
        let var = |k: &str| env::var(k).ok().filter(|v| !v.is_empty());
        let (wayland_display, x11_display) = (var("WAYLAND_DISPLAY"), var("DISPLAY"));
        let tools = TOOLS.iter().filter_map(|t| find_in_path(t).map(|p| (t.to_string(), p))).collect();
        Session {
            protocol: classify(wayland_display.is_some(), x11_display.is_some()),
            desktop: var("XDG_CURRENT_DESKTOP").or_else(|| var("DESKTOP_SESSION")),
            login_manager: login_manager(Path::new("/")),
            wayland_display, x11_display,
            installed_sessions: installed_sessions(),
            tools,
        }
    }
    pub fn has(&self, tool: &str) -> bool { self.tools.contains_key(tool) }
}

/// The sockets decide, not XDG_SESSION_TYPE, which is often stale over ssh, tmux or nested sessions.
fn classify(wayland: bool, x11: bool) -> Protocol {
    match (wayland, x11) { (true, _) => Protocol::Wayland, (_, true) => Protocol::X11, _ => Protocol::None }
}

fn login_manager(root: &Path) -> Option<String> {
    if let Ok(t) = fs::read_link(root.join("etc/systemd/system/display-manager.service")) {
        return t.file_stem().map(|s| s.to_string_lossy().into_owned());
    }
    // Debian records the choice here even without the systemd alias.
    if let Ok(s) = fs::read_to_string(root.join("etc/X11/default-display-manager")) {
        return Path::new(s.trim()).file_name().map(|s| s.to_string_lossy().into_owned());
    }
    // Fall back to a running process.
    fs::read_dir(root.join("proc")).ok()?.flatten().find_map(|e| {
        let comm = fs::read_to_string(e.path().join("comm")).ok()?;
        LOGIN_MANAGERS.contains(&comm.trim()).then(|| comm.trim().to_string())
    })
}

fn installed_sessions() -> Vec<String> {
    let mut out = vec![];
    for (dir, kind) in [("/usr/share/wayland-sessions", "wayland"), ("/usr/share/xsessions", "x11")] {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "desktop") {
                out.push(format!("{} ({kind})", e.path().file_stem().unwrap_or_default().to_string_lossy()));
            }
        }
    }
    out.sort();
    out
}

pub fn find_in_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let ok = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') { return Some(PathBuf::from(name)).filter(|p| ok(p)); }
    env::split_paths(&env::var_os("PATH")?).map(|d| d.join(name)).find(|p| ok(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wayland_wins_when_both_sockets_exist() {
        assert_eq!(classify(true, true), Protocol::Wayland);
        assert_eq!(classify(false, true), Protocol::X11);
        assert_eq!(classify(false, false), Protocol::None);
    }
    #[test]
    fn reads_login_manager_from_systemd_alias() {
        let root = env::temp_dir().join(format!("frameweave-lm-{}", std::process::id()));
        let dir = root.join("etc/systemd/system");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink("/usr/lib/systemd/system/sddm.service", dir.join("display-manager.service")).unwrap();
        assert_eq!(login_manager(&root).as_deref(), Some("sddm"));
        fs::remove_dir_all(root).unwrap();
    }
}
