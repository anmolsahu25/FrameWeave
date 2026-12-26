//! What does an application need? Decided from its file, without running it.
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::{collections::{BTreeSet, HashSet, VecDeque}, env, fs, io::Read, path::{Path, PathBuf}};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind { Elf, AppImage, Windows, Script, Flatpak }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Toolkit { Gtk, Qt, Sdl, Electron, Java }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaks { X11, Wayland, Both, Unknown }

#[derive(Debug, Clone, Serialize)]
pub struct App {
    pub path: PathBuf,
    pub args: Vec<String>,
    pub kind: Kind,
    pub toolkits: BTreeSet<Toolkit>,
    pub speaks: Speaks,
    pub why: String,
}

impl App {
    pub fn inspect(command: &[String]) -> Result<App> {
        let (first, rest) = command.split_first().context("no application given")?;
        if first.ends_with(".desktop") {
            let argv = desktop_exec(&fs::read_to_string(first).with_context(|| format!("reading {first}"))?)?;
            if argv[0].ends_with(".desktop") { bail!("{first}: Exec points at another .desktop file"); }
            return Self::inspect(&[argv, rest.to_vec()].concat());
        }
        let path = if Path::new(first).is_file() && (first.contains('/') || is_windows_name(first)) {
            fs::canonicalize(first)?
        } else {
            crate::session::find_in_path(first).with_context(|| format!("{first}: not found, or not executable"))?
        };
        let mut app = App { path, args: rest.to_vec(), kind: Kind::Elf, toolkits: BTreeSet::new(), speaks: Speaks::Unknown, why: String::new() };
        app.classify()?;
        Ok(app)
    }

    fn classify(&mut self) -> Result<()> {
        let mut head = Vec::new();
        fs::File::open(&self.path).with_context(|| format!("reading {}", self.path.display()))?.take(4096).read_to_end(&mut head)?;
        let name = self.path.file_name().unwrap_or_default().to_string_lossy().into_owned();

        if head.starts_with(b"MZ") || head.starts_with(LNK) || is_windows_name(&name) {
            self.kind = Kind::Windows;
            self.why = "Windows program: needs Wine or Bottles".into();
        } else if head.starts_with(b"\x7fELF") && head.get(8..10) == Some(b"AI") {
            self.kind = Kind::AppImage;
            self.why = "AppImage: contents are packed, so the toolkit cannot be read without running it".into();
        } else if head.starts_with(b"\x7fELF") {
            if name == "flatpak" { self.kind = Kind::Flatpak; self.why = "Flatpak: display access is set by its own sandbox".into(); return Ok(()); }
            self.classify_elf()?;
        } else {
            self.kind = Kind::Script;
            let dir = fs::canonicalize(&self.path)?.parent().map(Path::to_path_buf);
            if dir.is_some_and(|d| is_electron_dir(&d) || d.parent().is_some_and(is_electron_dir)) {
                self.toolkits.insert(Toolkit::Electron);
                self.speaks = Speaks::Both;
                self.why = "launcher script for an Electron app".into();
            } else {
                self.why = "script: toolkit unknown until it runs".into();
            }
        }
        Ok(())
    }

    fn classify_elf(&mut self) -> Result<()> {
        let real = fs::canonicalize(&self.path)?;
        let (direct, all) = libraries(&real)?;
        let has = |s: &HashSet<String>, p: &str| s.iter().any(|l| l.starts_with(p));
        for (prefix, tk) in [("libgtk-3", Toolkit::Gtk), ("libgtk-4", Toolkit::Gtk), ("libQt5Gui", Toolkit::Qt), ("libQt6Gui", Toolkit::Qt),
                             ("libSDL2", Toolkit::Sdl), ("libSDL3", Toolkit::Sdl), ("libjli", Toolkit::Java)] {
            if has(&all, prefix) { self.toolkits.insert(tk); }
        }
        if real.parent().is_some_and(is_electron_dir) { self.toolkits.insert(Toolkit::Electron); }

        let direct_x = has(&direct, "libX11.") || has(&direct, "libxcb.");
        let direct_wl = has(&direct, "libwayland-client.");
        let (any_x, any_wl) = (has(&all, "libX11.") || has(&all, "libxcb."), has(&all, "libwayland-client."));
        (self.speaks, self.why) = if self.toolkits.contains(&Toolkit::Java) {
            (Speaks::X11, "Java: the stock desktop toolkit is X11".into())
        } else if has(&all, "libgtk-x11-2.0") {
            (Speaks::X11, "GTK 2 is X11 only".into())
        } else if !self.toolkits.is_empty() && !self.toolkits.contains(&Toolkit::Electron) && direct_x && !direct_wl {
            (Speaks::X11, "its toolkit supports both, but the app also calls X11 directly".into())
        } else if !self.toolkits.is_empty() {
            (Speaks::Both, "its toolkit supports both".into())
        } else {
            match (any_x, any_wl) {
                (true, true) => (Speaks::Both, "links both X11 and Wayland libraries".into()),
                (true, false) => (Speaks::X11, "links only X11 libraries".into()),
                (false, true) => (Speaks::Wayland, "links only Wayland libraries".into()),
                (false, false) => (Speaks::Unknown, "links no display library: a terminal program, or it loads one at run time".into()),
            }
        };
        Ok(())
    }
}

/// Every Windows shortcut starts with its header size and the first bytes of a fixed id.
const LNK: &[u8] = &[0x4c, 0, 0, 0, 0x01, 0x14, 0x02, 0];

fn is_windows_name(s: &str) -> bool {
    let s = s.to_lowercase();
    [".exe", ".msi", ".lnk", ".bat", ".cmd"].iter().any(|e| s.ends_with(e))
}

/// Files every Electron/Chromium bundle ships next to its binary.
fn is_electron_dir(d: &Path) -> bool { d.join("chrome_100_percent.pak").exists() && d.join("icudtl.dat").exists() }

/// (direct, transitive) sonames.
fn libraries(path: &Path) -> Result<(HashSet<String>, HashSet<String>)> {
    let (direct, runpath) = needed(path)?;
    let mut all: HashSet<String> = direct.iter().cloned().collect();
    let mut queue: VecDeque<(String, Vec<PathBuf>)> = direct.iter().map(|l| (l.clone(), runpath.clone())).collect();
    let system = system_dirs();
    while let Some((lib, dirs)) = queue.pop_front() {
        // A missing or foreign-architecture library just ends that branch.
        let Some(p) = dirs.iter().chain(&system).map(|d| d.join(&lib)).find(|p| p.is_file()) else { continue };
        let Ok((deps, rp)) = needed(&p) else { continue };
        for d in deps { if all.insert(d.clone()) { queue.push_back((d, rp.clone())); } }
    }
    Ok((direct.into_iter().collect(), all))
}

fn needed(path: &Path) -> Result<(Vec<String>, Vec<PathBuf>)> {
    let data = fs::read(path)?;
    let elf = goblin::elf::Elf::parse(&data).with_context(|| format!("parsing {}", path.display()))?;
    let origin = path.parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned();
    let dirs = elf.runpaths.iter().chain(&elf.rpaths).flat_map(|r| r.split(':')).filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(s.replace("${ORIGIN}", &origin).replace("$ORIGIN", &origin))).collect();
    Ok((elf.libraries.iter().map(|s| s.to_string()).collect(), dirs))
}

fn system_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = env::var_os("LD_LIBRARY_PATH").map(|p| env::split_paths(&p).collect()).unwrap_or_default();
    v.extend(["/usr/lib", "/usr/lib64", "/lib", "/lib64", "/usr/local/lib"].map(PathBuf::from));
    v.push(format!("/usr/lib/{}-linux-gnu", env::consts::ARCH).into());
    v
}

/// The main Exec line of a .desktop file, split and with field codes removed.
fn desktop_exec(text: &str) -> Result<Vec<String>> {
    let mut main = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') { main = line == "[Desktop Entry]"; }
        else if let (true, Some(v)) = (main, line.strip_prefix("Exec").map(str::trim_start).and_then(|l| l.strip_prefix('='))) {
            let argv = split_exec(v.trim())?;
            if argv.is_empty() { bail!("empty Exec line"); }
            return Ok(argv);
        }
    }
    bail!("no Exec line in [Desktop Entry]")
}

fn split_exec(s: &str) -> Result<Vec<String>> {
    let (mut out, mut cur, mut quoted, mut started) = (vec![], String::new(), false, false);
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => { quoted = !quoted; started = true; }
            '\\' if quoted => cur.extend(it.next()),
            '%' => if it.next() == Some('%') { cur.push('%'); started = true; },
            c if c.is_whitespace() && !quoted => if started { out.push(std::mem::take(&mut cur)); started = false; },
            c => { cur.push(c); started = true; }
        }
    }
    if quoted { bail!("unbalanced quotes in Exec line"); }
    if started { out.push(cur); }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exec_line_quotes_and_field_codes() {
        let t = "[Desktop Action new]\nExec=wrong\n[Desktop Entry]\nExec=\"/opt/My App/run\" --x %U \"a \\\"b\\\"\" 100%%\n";
        assert_eq!(desktop_exec(t).unwrap(), ["/opt/My App/run", "--x", "a \"b\"", "100%"]);
        assert!(desktop_exec("[Desktop Entry]\nExec=\"oops\n").is_err());
        assert!(desktop_exec("[Desktop Entry]\nName=x\n").is_err());
    }
    #[test]
    fn recognises_windows_programs() {
        let p = env::temp_dir().join(format!("frameweave-{}.exe", std::process::id()));
        fs::write(&p, b"MZ\x90\x00").unwrap();
        assert_eq!(App::inspect(&[p.to_string_lossy().into_owned()]).unwrap().kind, Kind::Windows);
        fs::remove_file(p).unwrap();
        // A shortcut is recognised by its contents even without its extension.
        let p = env::temp_dir().join(format!("frameweave-lnk-{}", std::process::id()));
        fs::write(&p, LNK).unwrap();
        assert_eq!(App::inspect(&[p.to_string_lossy().into_owned()]).unwrap().kind, Kind::Windows);
        fs::remove_file(p).unwrap();
    }
}
