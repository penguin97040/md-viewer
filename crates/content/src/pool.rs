//! The app's side of the drawing helpers (see `worker`): starts them, shares them out, ends them.
//!
//! There are at most [`limits::MAX_SVG_HELPERS`], started when a picture needs one, used for many, and
//! ended after a while with nothing to do. A picture waits for a free one. A helper has a fixed time
//! for each picture and is killed when it runs out, so the wait always ends. Documents take turns, so
//! one with many slow pictures doesn't hold up another's. When the app exits, however it does, the
//! pipes close, and the helpers end by themselves.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::turns::Turns;
use crate::{limits, wire, worker, ContentError, SvgImage};

enum Mode {
    Helpers(Helpers),
    InThisProcess,
}

/// Unset, nothing is drawn: a program that forgets to choose shows no SVG images, rather than drawing
/// them where they can end it.
static MODE: OnceLock<Mode> = OnceLock::new();

pub(crate) fn use_helpers() {
    use_helper_program(this_program());
}

/// Has SVG images drawn by copies of `program`, which must call `worker::start_up` first thing.
pub fn use_helper_program(program: impl Into<PathBuf>) {
    MODE.get_or_init(|| Mode::Helpers(Helpers::new(program, worker::FLAG)));
}

/// Whether this program draws SVG images in helpers.
pub fn uses_helpers() -> bool {
    matches!(MODE.get(), Some(Mode::Helpers(_)))
}

/// Draws SVG images inside this process, where a hostile one can end it. For the tests and tools of
/// crates that have no helper program at hand, never for the app.
pub fn draw_unprotected_for_tests() {
    MODE.get_or_init(|| Mode::InThisProcess);
}

pub(crate) fn draw(svg: &[u8]) -> Result<SvgImage, ContentError> {
    match MODE.get() {
        Some(Mode::Helpers(h)) => h.draw(svg),
        Some(Mode::InThisProcess) => crate::raster::render_svg_image_unprotected(svg),
        None => Err(ContentError::Raster("this program has no drawing helper".into())),
    }
}

/// The program to start as a helper. On Linux this name is always the program that is running, even
/// after an update has replaced or removed its file. Elsewhere it's a path, and what's there now is
/// what starts. If that isn't a helper that talks as this one does, no SVG images are shown until the
/// app is started again.
fn this_program() -> PathBuf {
    if cfg!(target_os = "linux") {
        return "/proc/self/exe".into();
    }
    // An empty path doesn't start, and so shows no images.
    std::env::current_exe().unwrap_or_default()
}

/// Some helpers and the pictures waiting for them. The app has one of these; tests make their own.
pub struct Helpers(Arc<Pool>);

struct Pool {
    program: PathBuf,
    arg: OsString,
    loss_window: Duration,
    state: Mutex<State>,
    /// Something changed for those waiting: a helper is free, or it's someone else's turn.
    free: Condvar,
    /// A helper's time may be up sooner than the timekeeper thought.
    clock: Condvar,
}

#[derive(Default)]
struct State {
    helpers: Vec<Helper>,
    /// Helpers killed but perhaps not gone yet. Their memory still counts.
    ending: usize,
    next_id: u64,
    timekeeper: bool,
    /// Helpers in a row that didn't start.
    failed_starts: usize,
    /// Tickets of the pictures waiting for a helper.
    waiting: Turns<u64>,
    next_ticket: u64,
    /// When each document cost a helper, of late. Reloading a document doesn't change this.
    lost: HashMap<u64, Vec<Instant>>,
    lost_in_all: usize,
}

impl State {
    /// Whether a document has cost too many helpers of late.
    fn refused(&mut self, owner: u64, window: Duration) -> bool {
        self.lost.retain(|_, times| {
            times.retain(|t| t.elapsed() < window);
            !times.is_empty()
        });
        self.lost.get(&owner).is_some_and(|times| times.len() >= limits::MAX_LOST_HELPERS_PER_DOCUMENT)
    }
}

struct Helper {
    id: u64,
    child: Child,
    /// Here while the helper has nothing to do; otherwise with the thread whose picture it's drawing.
    pipes: Option<Pipes>,
    /// When to kill it: the end of the time for its picture, or of its time with nothing to do.
    until: Instant,
    overran: bool,
}

struct Pipes {
    to: ChildStdin,
    from: ChildStdout,
}

/// Why a picture didn't come back.
enum Fault {
    /// The helper never got as far as saying hello, which isn't the picture's doing.
    NotStarted(io::Error),
    Lost(io::Error),
}

fn not_started(e: &io::Error) -> ContentError {
    ContentError::Raster(format!("the drawing helper didn't start: {e}"))
}

fn end(mut child: Child) -> io::Result<std::process::ExitStatus> {
    // One that has already ended keeps the status it ended with.
    let _ = child.kill();
    child.wait()
}

impl Helpers {
    /// `program` started with `arg` has to end up in `worker::serve`.
    pub fn new(program: impl Into<PathBuf>, arg: impl Into<OsString>) -> Self {
        Self::with_loss_window(program, arg, limits::LOSS_WINDOW)
    }

    /// The same with another `limits::LOSS_WINDOW`, for tests.
    pub fn with_loss_window(program: impl Into<PathBuf>, arg: impl Into<OsString>, loss_window: Duration) -> Self {
        Self(Arc::new(Pool { program: program.into(), arg: arg.into(), loss_window, state: Mutex::default(), free: Condvar::new(), clock: Condvar::new() }))
    }

    /// Helpers that died or were killed over a picture.
    pub fn lost(&self) -> usize {
        self.0.lock().lost_in_all
    }

    /// Process ids of the helpers there are.
    pub fn ids(&self) -> Vec<u32> {
        self.0.lock().helpers.iter().map(|h| h.child.id()).collect()
    }

    /// Draws a picture for this thread's document (see `set_render_owner`), waiting for a helper if need be.
    pub fn draw(&self, svg: &[u8]) -> Result<SvgImage, ContentError> {
        let pool = &self.0;
        let owner = crate::render_owner();
        let (id, mut pipes, fresh) = pool.take(owner)?;
        match pool.exchange(id, &mut pipes, fresh, svg) {
            Ok(reply) => {
                pool.give_back(id, pipes);
                reply
            }
            Err(fault) => Err(pool.lose(id, pipes, owner, fault)),
        }
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        // Nothing is being drawn, as that borrows `self`. The timekeeper finds nothing left, and ends.
        let helpers = std::mem::take(&mut self.0.lock().helpers);
        helpers.into_iter().for_each(|h| drop(end(h.child)));
        self.0.clock.notify_one();
    }
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing that can panic runs half way through a change.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A helper to use, and whether it has only just been started.
    fn take(self: &Arc<Self>, owner: u64) -> Result<(u64, Pipes, bool), ContentError> {
        let mut s = self.lock();
        s.next_ticket += 1;
        let ticket = s.next_ticket;
        s.waiting.push(owner, ticket);
        let r = loop {
            if s.refused(owner, self.loss_window) {
                break Err(ContentError::Raster("too many of this document's SVG images failed".into()));
            }
            if s.failed_starts >= limits::MAX_FAILED_STARTS {
                break Err(ContentError::Raster("the drawing helper doesn't start".into()));
            }
            if s.waiting.next() == Some(&ticket) {
                if let Some(r) = self.free_or_new(&mut s) {
                    s.waiting.pop();
                    break r;
                }
            }
            s = self.free.wait(s).unwrap_or_else(|e| e.into_inner());
        };
        if r.is_err() {
            s.waiting.remove(&ticket);
        }
        // It's the next one's turn, and there may be another helper for it.
        self.free.notify_all();
        r
    }

    /// A helper with nothing to do, or a new one if there's room.
    fn free_or_new(self: &Arc<Self>, s: &mut State) -> Option<Result<(u64, Pipes, bool), ContentError>> {
        while let Some(i) = s.helpers.iter().position(|h| h.pipes.is_some() && !h.overran) {
            let h = &mut s.helpers[i];
            // One can have been ended from outside while it had nothing to do.
            if let (Ok(None), Some(pipes)) = (h.child.try_wait(), h.pipes.take()) {
                h.until = Instant::now() + limits::SVG_IMAGE_BUDGET;
                self.clock.notify_one();
                return Some(Ok((h.id, pipes, false)));
            }
            let _ = end(s.helpers.swap_remove(i).child);
        }
        if s.helpers.len() + s.ending >= limits::MAX_SVG_HELPERS {
            return None;
        }
        Some(self.start(s).map(|(id, pipes)| (id, pipes, true)).map_err(|e| {
            s.failed_starts += 1;
            not_started(&e)
        }))
    }

    fn start(self: &Arc<Self>, s: &mut State) -> io::Result<(u64, Pipes)> {
        // The timekeeper first, as without it nothing would stop a helper.
        if !s.timekeeper {
            let pool = self.clone();
            std::thread::Builder::new().name("mdv-svg-time".into()).spawn(move || pool.keep_time())?;
            s.timekeeper = true;
        }
        let mut command = Command::new(&self.program);
        command.arg(&self.arg).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        }
        // One at a time, in tests with several pools too: on macOS a pipe made while another process is
        // starting can leak into it, and then doesn't close when this helper dies.
        static STARTING: Mutex<()> = Mutex::new(());
        let one = STARTING.lock().unwrap_or_else(|e| e.into_inner());
        let mut child = command.spawn()?;
        drop(one);
        let (Some(to), Some(from)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = end(child);
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        s.next_id += 1;
        let id = s.next_id;
        s.helpers.push(Helper { id, child, pipes: None, until: Instant::now() + limits::SVG_HELPER_START, overran: false });
        self.clock.notify_one();
        Ok((id, Pipes { to, from }))
    }

    fn exchange(&self, id: u64, pipes: &mut Pipes, fresh: bool, svg: &[u8]) -> Result<Result<SvgImage, ContentError>, Fault> {
        if fresh {
            wire::read_hello(&mut pipes.from).map_err(Fault::NotStarted)?;
            // Its time for the picture starts now.
            let mut s = self.lock();
            s.failed_starts = 0;
            if let Some(h) = s.helpers.iter_mut().find(|h| h.id == id) {
                h.until = Instant::now() + limits::SVG_IMAGE_BUDGET;
            }
            drop(s);
            self.clock.notify_one();
        }
        wire::write_request(&mut pipes.to, svg).map_err(Fault::Lost)?;
        wire::read_reply(&mut pipes.from).map_err(Fault::Lost)
    }

    fn give_back(&self, id: u64, pipes: Pipes) {
        let mut s = self.lock();
        let Some(i) = s.helpers.iter().position(|h| h.id == id) else { return };
        if s.helpers[i].overran {
            // Its time ran out as the reply arrived, so it has been killed.
            let _ = end(s.helpers.swap_remove(i).child);
        } else {
            s.helpers[i].pipes = Some(pipes);
            s.helpers[i].until = Instant::now() + limits::SVG_HELPER_IDLE;
        }
        self.free.notify_all();
    }

    /// Ends a helper that failed, counts it against the document, and says what went wrong.
    fn lose(&self, id: u64, pipes: Pipes, owner: u64, fault: Fault) -> ContentError {
        let mut s = self.lock();
        let helper = s.helpers.iter().position(|h| h.id == id).map(|i| s.helpers.swap_remove(i));
        s.ending += 1;
        match fault {
            Fault::NotStarted(_) => s.failed_starts += 1,
            Fault::Lost(_) => {
                s.lost.entry(owner).or_default().push(Instant::now());
                s.lost_in_all += 1;
            }
        }
        drop(s);
        let overran = helper.as_ref().is_some_and(|h| h.overran);
        let status = helper.and_then(|h| end(h.child).ok());
        drop(pipes);
        self.lock().ending -= 1;
        // All, because this document's other pictures may now be refused.
        self.free.notify_all();
        let code = status.and_then(|s| s.code());
        match fault {
            Fault::NotStarted(e) => not_started(&e),
            Fault::Lost(_) if overran || code == Some(worker::EXIT_LATE) => ContentError::Timeout,
            Fault::Lost(_) if code == Some(worker::EXIT_MEMORY) => ContentError::TooLarge("SVG used too much memory".into()),
            Fault::Lost(e) if e.kind() == io::ErrorKind::InvalidData => ContentError::Raster(format!("the drawing helper's reply was refused: {e}")),
            Fault::Lost(_) => ContentError::Raster(format!("the drawing helper died: {}", status.map_or("unknown".into(), |s| s.to_string()))),
        }
    }

    /// Kills helpers whose time is up. Runs on its own thread for as long as there are any.
    fn keep_time(&self) {
        let mut s = self.lock();
        loop {
            let now = Instant::now();
            while let Some(i) = s.helpers.iter().position(|h| h.until <= now && h.pipes.is_some()) {
                let _ = end(s.helpers.swap_remove(i).child);
            }
            // The thread waiting for one of these sees its pipe close, and does the rest.
            for h in s.helpers.iter_mut().filter(|h| h.until <= now && !h.overran) {
                h.overran = true;
                let _ = h.child.kill();
            }
            if s.helpers.is_empty() {
                s.timekeeper = false;
                return;
            }
            let next = s.helpers.iter().filter(|h| !h.overran).map(|h| h.until).min();
            let wait = next.map_or(Duration::from_secs(3600), |t| t.saturating_duration_since(now));
            s = self.clock.wait_timeout(s, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}
