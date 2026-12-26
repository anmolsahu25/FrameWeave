# FrameWeave

Runs an application on whichever Linux session you are logged in to, without changing session.
Written in Rust. Version 0.1: early, tested only on virtual displays so far.

```sh
cargo build --release
frameweave doctor                      # what this machine has and can run
frameweave inspect firefox             # what an app needs and how it would run
frameweave run firefox                 # Linux program, .desktop file or AppImage
frameweave run setup.exe               # through Wine; also .msi, .bat and .lnk shortcuts
frameweave run --bottle games setup.exe
frameweave run --isolate some-x11-app  # own X server (Wayland sessions)
frameweave bridge foot                 # Wayland app on an X11 desktop
frameweave bench firefox               # measure every path that can run an app
```

## How each case is handled

| Application | On a Wayland session | On an X11 session |
|---|---|---|
| Wayland | native | **FrameWeave's own translator** (`src/bridge`) |
| X11 | Xwayland, shared or private | native |
| Windows | Wine or Bottles | Wine or Bottles |

SDDM, GDM and LightDM only start the session. Applications never talk to them, so nothing needs
translating; `doctor` reports which one you use. Any desktop works, because apps are matched to its
display protocol (X11 or Wayland), not to its name.

## What is Rust and what is not

FrameWeave and its Wayland-to-X11 translator are Rust, including the protocol code: they do not link
libwayland or libX11, and `unsafe` is forbidden in this crate. They start these external programs when
needed: Wine and Xwayland (C), xwayland-satellite (Rust), Bottles (Python).

## Measuring paths

`frameweave bench APP` opens and closes the app on every path that applies: one warm-up and five
measured runs each, in changing order. Close other programs first. It records time to the first picture, processor,
GPU and memory use, and frame times, prints a summary, and saves every run as JSON lines in
`~/.local/share/frameweave/bench/`. `--check` then opens each path again and asks which features work.

The app gets an empty temporary profile, so repeated starts cannot damage your settings. This is not a
sandbox. Apps that need a login or your files need `--real-profile`.

Read the numbers with care:

- "ok" means a window opened and stayed open, not that everything works.
- App CPU, GPU and memory leave out the desktop's own compositor and X server. Display CPU is what
  those two use, for all windows, so keep other windows still. On X11 it covers only the X server.
- An idle app only tests starting and memory. Give it something that keeps drawing, for example
  `frameweave bench mpv --no-config av://lavfi:testsrc2=size=1280x720:rate=60`.
- Frames are what the app submitted, or what the translator passed on; neither is what the screen
  showed, and input delay is not measured. An idle app draws few frames, so its FPS says little.
- X11 frames are counted from drawing activity. An app that draws one picture in several steps can be
  counted more than once.
- On X11 the first picture is the first drawing after the window opens. It is left blank if an app
  draws within about 2 ms and then stops, because the bench may not be watching yet.
- GPU use is read from the kernel's per-process counters. NVIDIA's own driver does not provide them.
- Flatpak apps cannot be measured yet.

## Translator limits

- No GPU path. Frames are copied by the CPU, so OpenGL apps use software rendering. Vulkan is
  untested. Not suitable for games yet.
- One screen at scale 1: no HiDPI or multi-monitor support.
- Clipboard is text only, up to 200 KB. No drag and drop, touch, or input methods.
- The keyboard layout is read once at start.

`--isolate` stops other X11 apps from reading the app's input. It is not a sandbox: the app can still
read your files and connect to other display sockets. It does not cover Wine's X11 driver.

## Not tested yet

Bottles, AppImages, Electron and Qt apps, Wine's Wayland driver, and most real
desktops. So far `bench` has run on one: KDE on Wayland with Intel graphics.

## Tests

`cargo test` needs `Xvfb`. It includes clients that send garbage, lie about buffer sizes, and
build looping window trees.
