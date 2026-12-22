# Building MD Viewer

MD Viewer is a Rust workspace. The result is one executable. Rust is pinned by
`rust-toolchain.toml` (1.99.1), so `cargo` installs it on first use.

## Layout

| Path | Purpose |
| --- | --- |
| `crates/app` | The binary: windows, tabs, chrome, settings, printing. Depends on the others. |
| `crates/reader` | Markdown parsing, the document model, layout and the reading view. |
| `crates/content` | Maths and diagrams as SVG (RaTeX, merman), and drawing SVG images in a helper process, with no GPUI types. |
| `crates/platform` | Tab-movement and native-window logic that doesn't need GPUI. |
| `crates/print` | The paginated light-theme PDF. |
| `crates/theme` | Colour tokens, generated from `design/tokens.json`. |
| `vendor/gpui-pre-windows` | Zed's Windows backend for GPUI with the shader change described below. |
| `assets/` | Fonts (Geist and the derived MDV Serif), the icon, the macOS bundle files. |
| `scripts/` | Release, packaging and generator scripts (each has a header comment). |
| `docs/` | These notes and the README screenshots. |

Pinned stack: `gpui-pre =0.3.11` and `gpui-pre-platform =0.3.11` (a snapshot of Zed's GPUI
published on crates.io, Apache-2.0). Every dependency is pinned with `=` in the root
`Cargo.toml`, and `Cargo.lock` is committed. CI builds with `--locked`.

## Graphics requirements

GPUI draws on the GPU, so the app needs a working driver at run time: Direct3D 11 on Windows,
Vulkan on Linux (with X11 or Wayland), Metal on macOS. A software Vulkan driver such as Mesa's
lavapipe works, only slowly. There is no web view, so neither WebView2 nor WebKitGTK is needed.

## Build on Linux

Packages (Ubuntu 24.04 or later):
`build-essential clang lld cmake pkg-config libxkbcommon-x11-dev libxkbcommon-dev libwayland-dev
libxcb1-dev libxcb-xkb-dev libx11-xcb-dev libfontconfig-dev libfreetype-dev libasound2-dev
libssl-dev libvulkan1 mesa-vulkan-drivers`.

```sh
cargo build --release
cargo test --workspace
```

To run under Xvfb with software Vulkan (unset `WAYLAND_DISPLAY` so GPUI picks X11):

```sh
Xvfb :201 -screen 0 1920x1080x24 &
DISPLAY=:201 openbox &
env -u WAYLAND_DISPLAY DISPLAY=:201 VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
  target/release/md-viewer file.md
```

## The SVG helper process

SVG images in documents aren't drawn in the app's own process. A small hostile file can run out of
memory, overflow the stack or panic while unwinding, and in Rust each of those ends the process. The app
starts copies of itself with the single argument `--svg-helper/` and sends each picture to one over a
pipe. (Every other argument is a file to open, and a name with a slash at the end can't be a file.)
The code is in `crates/content/src`: `worker.rs` is the helper, `pool.rs` the app's side, `wire.rs` what
they say to each other and `alloc.rs` the memory limit.

- `mdv_content::worker::start_up()` has to be the first call in `main`. It runs the helper if this is
  one, and otherwise turns helpers on. A program that doesn't call it draws no SVG images.
- The binary has to declare `mdv_content::alloc::Limited` as its global allocator. It counts nothing
  in the app. In a helper it ends the process before more than 1 GB is held. A helper refuses to start
  without it.
- The numbers are in `mdv_content::limits`: two helpers, 1 GB each, 5 seconds for a picture, ended
  after 10 seconds with nothing to do, and six lost helpers for one document in two minutes. A helper
  also ends when its standard input closes, as it does however the app ends, or by itself after
  8 seconds on one picture.
- Documents take turns (`turns.rs`), both for helpers and for the reader's image threads.
- A helper turns off Windows' crash dialogs and, elsewhere, memory dumps for itself, and never installs the app's own crash message.
- On Linux the helper is started from `/proc/self/exe`, so it's the same program even after an update
  has replaced the file. Elsewhere it's whatever is at the app's path. If that can't be a helper,
  SVG images aren't shown until the app is restarted.
- Diagrams and maths are still drawn in the app, on threads.

`cargo test -p mdv-content --test svg_helper` runs hostile and ordinary files through a test-only
program, `svg-helper-for-tests`, and `cargo test -p md-viewer --test drawing_helper` through the app
itself, including Save as PDF. Releases are built with `-p md-viewer`, which doesn't build the test
program, and `default-members` in the root `Cargo.toml` keeps it out of a plain `cargo build` or
`cargo run`. That also means `cargo test` needs `--workspace` to test everything. Tests in other crates that draw an SVG image call
`mdv_content::pool::draw_unprotected_for_tests()`, which the app must never do.

## Windows

### Official releases

The release workflow builds on a Windows runner for `x86_64-pc-windows-msvc` with
`--features precompiled-shaders`. `build.rs` in `vendor/gpui-pre-windows` then compiles the HLSL
shaders with `fxc.exe` from the Windows SDK and links the bytecode into the executable. The app
never compiles shaders when it starts and stores none on disk. All it keeps under `%LOCALAPPDATA%`
is an empty lock file, `md-viewer-1\<user>-<session>.lock`, which decides which process receives the
files of later launches.

Two flags control which DLLs the executable loads:

- `/DEPENDENTLOADFLAG:0x800`, set by `crates/app/build.rs` for every MSVC build, makes Windows look
  for the imported DLLs in System32 only. Otherwise one planted beside the executable, in Downloads
  for example, could be loaded.
- `-C target-feature=+crt-static`, set in `RUSTFLAGS` by the workflow, links the C runtime in, so the
  app starts on a PC without the Visual C++ runtime.

Two guards stop a release shipping any other way:

- `MDV_REQUIRE_PRECOMPILED_SHADERS=1` (set by the workflow) makes the build fail if the feature is
  off.
- `scripts/check-release-binary.sh windows <exe> [report]` runs after the build and fails unless the
  file holds the compiled shaders (`DXBC` blobs) and has no reference to `D3DCompile`,
  `d3dcompiler_47` or `shader-cache`. Of the 18 shaders two compile to the same bytes, so it expects
  the number of distinct blobs that the build wrote to the file named by `MDV_SHADER_REPORT`, or 17
  without that report. It also fails on build-machine paths, and, through
  `scripts/check-pe-loading.py` (Python 3), if either DLL flag above is missing.

To make the same build by hand on Windows (Visual Studio Build Tools and the Windows SDK, which
provides `fxc.exe`; `GPUI_FXC_PATH` points at it if it isn't found automatically):

```sh
export RUSTFLAGS="-C target-feature=+crt-static"   # add the path remapping below for publishing
cargo build --release --target x86_64-pc-windows-msvc -p md-viewer --features precompiled-shaders
```

### Cross-build from Linux (testing only)

Needs `mingw-w64` and the Rust target (listed in `rust-toolchain.toml`). There is no Windows SDK
or `fxc.exe` on Linux, so this build compiles the shaders when the app starts with the system
`d3dcompiler_47.dll` and keeps compiled bytecode in `%LOCALAPPDATA%\md-viewer\shader-cache`. It is
for trying changes on a Windows machine. Don't publish it.

```sh
sudo apt-get install -y mingw-w64
cargo build --release --target x86_64-pc-windows-gnu -p md-viewer
```

Check the build still compiles with `cargo check --target x86_64-pc-windows-gnu -p md-viewer`.

### What `vendor/gpui-pre-windows` changes

Upstream precompiles the shaders in `build.rs` only when the build machine is Windows and the
build isn't a debug one, and has no fallback, so a Linux host can't produce a Windows build. The
copy here (0.3.11, taken from the published crate) differs in these ways:

1. The `precompiled-shaders` feature chooses between the two ways of getting shader bytecode:
   built in with `fxc.exe` (feature on) or compiled when the app starts, shared between windows
   and stored on disk (feature off).
2. `build.rs` honours `MDV_REQUIRE_PRECOMPILED_SHADERS`, runs `fxc.exe` only for the feature and
   writes the distinct blob count to `MDV_SHADER_REPORT`.
3. `src/events.rs` differs trivially, with no change in behaviour.

The `fxc.exe` path can't be built on Linux; the release workflow builds and checks it. The copy also
carries upstream's `gpu_specs()`, which loads the graphics vendor's library by bare name (through
`with_dll_library` in `src/util.rs`), so it must stay uncalled.

## macOS

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --target aarch64-apple-darwin -p md-viewer
MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --target x86_64-apple-darwin -p md-viewer
bash scripts/package-macos.sh 1.0.0 MD-Viewer-macos.zip \
  target/aarch64-apple-darwin/release/md-viewer target/x86_64-apple-darwin/release/md-viewer
```

`scripts/package-macos.sh` makes `MD Viewer.app` from `assets/macos/Info.plist.template` (document
types for `.md` and `.markdown`) and `assets/macos/icon.icns`, joins the two builds into one
universal binary, signs it ad hoc and zips it. It is not notarised. `icon.icns` is made from
`assets/appicon.png` by `python3 scripts/make-icns.py`.

GPUI's Metal shaders are compiled at run time (`runtime_shaders`), so the build needs no Xcode Metal
toolchain.

On Linux, `cargo check --target aarch64-apple-darwin` works only with a stand-in for one generated
Metal file that the GPUI build script produces on a Mac. Builds and tests run on the macOS CI
runner, and the packaged app has been tested on a Mac.

## Release builds

The release profile is fat LTO with `opt-level = "s"` (and `"z"` for diagrams and PDF code) and
stripped symbols; see the comment in `Cargo.toml` for the measurements. `panic` stays `unwind`,
since render panics are contained with `catch_unwind`.

Compiled-in panic messages hold source paths. Stable Cargo has no `trim-paths`, so a build for
publishing replaces those prefixes, as the release workflow does:

```sh
export RUSTFLAGS="--remap-path-prefix=$HOME/.cargo=/cargo --remap-path-prefix=$HOME/.rustup=/rustup --remap-path-prefix=$(git rev-parse --show-toplevel)=/src"
cargo build --release --target x86_64-unknown-linux-gnu -p md-viewer
bash scripts/check-release-binary.sh other target/x86_64-unknown-linux-gnu/release/md-viewer
```

### Releasing

1. Set the version in `crates/app/Cargo.toml` and in `crates/app/windows/app.rc` (all four
   places), and update the README if needed.
2. Tag `vX.Y.Z` and push the tag. `scripts/check-version.sh` stops the build if the tag and the
   files disagree.
3. `.github/workflows/release.yml` runs the dependency checks, then builds Windows (x86-64),
   macOS (universal, zipped `.app`) and Linux (x86-64, `.tar.gz`), and runs the binary checks. The
   last job, the only one with write permission, attests the files, attaches them and
   `SHA256SUMS.txt` to a draft release, and then publishes it. It never replaces a published
   release: if one exists for the tag, it fails. A draft left by a failed run is deleted and made
   again.

## Dependency policy

CI (`.github/workflows/dependencies.yml`) runs `cargo test` on Windows, macOS and Linux, then
`cargo audit` (RustSec advisories) and `cargo deny check` (advisories, licences, sources and
duplicate versions, configured in `deny.toml`). It also runs weekly, since advisories appear
without any change here. Every exception in `deny.toml` carries a reason; remove it when the cause
goes away. `python3 scripts/generate-licences.py` rewrites the crate list in `THIRD-PARTY.md`, and CI
fails if it's stale.

### Risks to watch

- **GPUI changes weekly.** The `gpui-pre` crates are snapshots of Zed's main branch, pinned
  exactly. Upgrade deliberately, on a branch, never in the week of a release: bump the snapshot,
  rebase the `vendor/gpui-pre-windows` changes onto the new crate, then run the tests and the
  platform checks (`cargo check` for Windows and macOS, a real run on Windows). Staying on one
  snapshot is safe, since nothing is fetched at run time; the cost of waiting is only that fixes
  to GPUI itself, and to security issues in its dependencies, arrive late.
- **merman is an alpha** (`0.10.0-alpha.1`). It draws the diagrams in release builds. Keep it pinned
  exactly, keep the guards that catch a panic or a runaway render so one diagram fails and not the
  app, move to its first stable release when it appears, and re-run the diagram samples on each
  bump.

## Regenerating theme tokens

```sh
python3 scripts/generate-theme.py
```

This rewrites `crates/theme/src/generated.rs` from `design/tokens.json`. CI regenerates it and
fails if the committed file differs.

## Fonts

Geist, Geist Mono and Geist Serif live in `assets/fonts`. Geist Serif has only one weight and no
italic, so `scripts/derive-serif.py` builds the MDV Serif bold and italic faces from it (needs
fonttools and skia-pathops). Licence: [THIRD-PARTY.md](../THIRD-PARTY.md).

## Screenshots

`docs/screenshots/*.png` are 1280 x 800 and are made by `scripts/screenshots.sh`; see the header
of that script for what it needs. Regenerate them after interface changes.

## Test switches (environment variables)

These exist only in a build with `--features dev-harness`. A default build reads no `MDV_` variable
at all, so never ship one built with the feature: `MDV_SCRIPT` runs a script of commands, including
shell commands. They're all in `crates/app/src/harness.rs`, `crates/app/src/demo.rs` and
`crates/reader/src/ui/script.rs`.

`MDV_DEMO` takes a comma list: `light`, `find`, `settings`, `tools` (narrow overflow menu), `web`,
`toast`. Settings are read from and saved to the real config folder, so set `XDG_CONFIG_HOME` to a
scratch folder when testing on Linux.
`MDV_SIZE=800x600` sets the window size, `MDV_PLATFORM=mac` forces the macOS layout, and
`MDV_PERF=1` prints first-render and TOC row-build timings.

X11 note: GPUI only drops the window manager frame when a compositor is running and the window
manager advertises `_GTK_FRAME_EXTENTS` (xfwm4 does; Openbox does not). Without both, the system
frame stays and the app header sits inside it.
