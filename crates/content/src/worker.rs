//! A drawing helper: a copy of the app that draws SVG images from documents and nothing else.
//!
//! A few hundred bytes of SVG can ask for more memory than there is, recurse until the stack runs out,
//! or panic while unwinding, and in Rust each of those ends the process. What a file will do can't be
//! told in advance without doing it. So it's done in a process the app can lose. The app starts itself
//! with [`FLAG`], and `pool` sends files and gets pixels back (`wire`).
//!
//! A helper shows nothing, opens no files and makes no connections. It ends when the app closes its
//! standard input, when it would pass its memory limit, and when a file takes too long.

use std::ffi::OsStr;
use std::io::Write;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};

use crate::{alloc, limits, pool, raster, wire, ContentError};

/// The only argument of a helper. Every other argument is a file to open, and a name that ends in a
/// slash can only be a folder.
pub const FLAG: &str = "--svg-helper/";

// How a helper says why it ended. Not values the system or Rust's runtime use.
pub(crate) const EXIT_MEMORY: i32 = 81;
pub(crate) const EXIT_LATE: i32 = 82;
pub(crate) const EXIT_PANIC: i32 = 83;

/// The first thing the app does. In a helper this draws until the app is finished with it and returns
/// true, and the program has nothing left to do. Otherwise it returns false, and SVG images are drawn
/// in helpers from here on.
pub fn start_up() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(OsStr::new(FLAG)) && args.next().is_none() {
        serve();
        return true;
    }
    pool::use_helpers();
    false
}

/// Panics since the request being drawn began.
static PANICS: AtomicU32 = AtomicU32::new(0);

/// Keeps panics silent, as each becomes a reply. A second one while the first unwinds would abort,
/// which Windows and some desktops report as a crash, so this ends the process quietly before that.
#[doc(hidden)]
pub fn end_on_second_panic() {
    std::panic::set_hook(Box::new(|_| {
        if PANICS.fetch_add(1, Ordering::SeqCst) > 0 {
            std::process::exit(EXIT_PANIC);
        }
    }));
}

/// Answers requests until standard input closes.
pub fn serve() {
    // A file that overflows the stack crashes this process, which is no news to anyone.
    mdv_platform::no_crash_dialogs();
    if !alloc::limit(limits::SVG_HELPER_BYTES) {
        return; // Without the limit this process is no protection.
    }
    end_on_second_panic();
    let (turn, turns) = channel();
    let Ok(_) = std::thread::Builder::new().stack_size(limits::WORKER_STACK).spawn(move || answer(&turn)) else { return };
    // Each request sends once when it begins and once when it's done. An error means there'll be no more.
    while turns.recv().is_ok() {
        match turns.recv_timeout(limits::SVG_HELPER_DEADLINE) {
            Ok(()) => {}
            // The app has usually ended this process by now. It may have died, or forgotten.
            Err(RecvTimeoutError::Timeout) => std::process::exit(EXIT_LATE),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn answer(turn: &Sender<()>) {
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    if output.write_all(wire::HELLO).and_then(|()| output.flush()).is_err() {
        return;
    }
    let turn = || {
        let _ = turn.send(());
    };
    while let Ok(svg) = wire::read_request(&mut input, turn) {
        PANICS.store(0, Ordering::SeqCst);
        let reply = catch_unwind(AssertUnwindSafe(|| raster::draw_svg_image(&svg))).unwrap_or_else(|p| Err(ContentError::Panic(crate::guard::panic_text(p))));
        if wire::write_reply(&mut output, &reply).is_err() {
            return;
        }
        drop((svg, reply));
        turn();
    }
}
