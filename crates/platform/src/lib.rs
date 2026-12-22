//! Platform and tab-movement logic that does not depend on GPUI.
//!
//! All windows live in one process, so tab movement needs no coordinator and no RPC. The pieces:
//!
//! - [`drag`]: the press / drag / release / cancel state machine, including stale-press detection.
//! - [`order`]: where a tab lands in a strip, and which tab is active afterwards.
//! - [`placement`]: where a detached window opens, constrained to the display work area.
//! - [`single_instance`]: later launches hand their paths to the first process, and exit.
//! - [`native`]: what GPUI does not expose, namely the pointer position on the desktop, which
//!   window is really on top there, and the work area. Linux/X11 and Windows have been run. Wayland
//!   and macOS report no native route.

pub mod drag;
pub mod native;
pub mod order;
pub mod placement;
pub mod single_instance;

/// A point in physical desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopPoint {
    pub x: i32,
    pub y: i32,
}

/// A rectangle in physical desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl DesktopRect {
    pub fn contains(&self, p: DesktopPoint) -> bool {
        p.x >= self.x && p.y >= self.y && p.x < self.x + self.width && p.y < self.y + self.height
    }

    pub fn intersect(&self, o: &DesktopRect) -> Option<DesktopRect> {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = (self.x + self.width).min(o.x + o.width);
        let b = (self.y + self.height).min(o.y + o.height);
        (r > x && b > y).then_some(DesktopRect { x, y, width: r - x, height: b - y })
    }
}

/// Asks the system not to show a dialog or keep a memory dump if this process crashes, or (on Windows)
/// if a file or disk it needs is missing. For a process whose crashes are expected and handled by
/// another. A dump would be as large as the memory a hostile file made it use.
pub fn no_crash_dialogs() {
    #[cfg(windows)]
    // SAFETY: it takes flags by value and only sets this process's error mode.
    unsafe {
        use windows::Win32::System::Diagnostics::Debug::{SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX};
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
    #[cfg(unix)]
    // SAFETY: both calls take plain values, read the struct only for the call, and change limits of
    // this process alone. Failure leaves things as they were, which is no worse than not asking.
    unsafe {
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        libc::setrlimit(libc::RLIMIT_CORE, &none);
        // Crash collectors that are piped the dump ignore the size limit but not this.
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
    }
}

/// Tells the reader the app has hit a fatal error and has to close. Called from a panic hook, so it
/// allocates little and blocks until dismissed. Elsewhere than Windows the report on standard error
/// is what there is: a GUI toolkit can't safely be used here.
pub fn show_fatal_error(text: &str) {
    #[cfg(windows)]
    unsafe {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_TASKMODAL};
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        MessageBoxW(None, PCWSTR(wide.as_ptr()), w!("MD Viewer"), MB_OK | MB_ICONERROR | MB_TASKMODAL);
    }
    #[cfg(not(windows))]
    eprintln!("{text}");
}
