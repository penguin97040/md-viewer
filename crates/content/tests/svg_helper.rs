//! SVG images drawn the way the app draws them, by a helper process (`src/worker.rs`, `src/pool.rs`):
//! hostile files cost a helper and nothing more, and ordinary ones come out exactly as they would here.
//! To be safe while changing any of it, run this under a memory limit:
//!
//! (ulimit -v 14000000; cargo test -p mdv-content --test svg_helper -- --nocapture)

use std::process::Command;
use std::time::{Duration, Instant};

use mdv_content::pool::Helpers;
use mdv_content::{limits, new_render_owner, render_svg_image, render_svg_image_unprotected, set_render_owner, worker, ContentError, SvgImage};

const PROGRAM: &str = env!("CARGO_BIN_EXE_svg-helper-for-tests");
const NS: &str = r#"xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink""#;
/// Longer than any one picture can take, on a machine many times slower than it should be.
const SOON: Duration = Duration::from_secs(60);

fn helpers() -> Helpers {
    Helpers::new(PROGRAM, worker::FLAG)
}

fn svg(body: &str) -> String {
    format!(r#"<svg {NS} width="800" height="600">{body}</svg>"#)
}

/// Draws as a new document, so that one case's failures don't count against the next.
fn draw(h: &Helpers, name: &str, doc: &str) -> Result<SvgImage, ContentError> {
    set_render_owner(new_render_owner());
    let t = Instant::now();
    let r = h.draw(doc.as_bytes());
    let outcome = r.as_ref().map_or_else(|e| e.to_string(), |_| "drawn".into());
    println!("{name:<32} {:>6} ms  {outcome}", t.elapsed().as_millis());
    assert!(t.elapsed() < SOON, "{name}");
    r
}

/// How a file is meant to end the helper that draws it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// It passes its memory limit, and says so.
    Memory,
    /// It dies: of a stack overflow, say.
    Death,
    /// It's killed when its time is up.
    Late,
    /// Memory or time, whichever runs out first on this machine.
    Either,
}

fn costs_a_helper(h: &Helpers, name: &str, doc: &str, end: End) {
    let lost = h.lost();
    let e = draw(h, name, doc).map(|_| ()).expect_err(name);
    assert_eq!(h.lost(), lost + 1, "{name} should have ended its helper: {e}");
    let memory = matches!(&e, ContentError::TooLarge(m) if m.contains("used too much memory"));
    let late = e == ContentError::Timeout;
    let died = matches!(&e, ContentError::Raster(m) if m.contains("helper died"));
    let right = match end {
        End::Memory => memory,
        // Windows can take its time over a crash, long enough for the helper to be killed first.
        End::Death => died || cfg!(windows) && late,
        End::Late => late,
        End::Either => memory || late,
    };
    assert!(right, "{name} should end by {end:?}: {e}");
    let after = draw(h, "  and then", &svg(r#"<rect width="80" height="60" fill="red"/>"#)).expect(name);
    assert_eq!(after.image.pixels[..4], [255, 0, 0, 255], "{name}");
}

/// References made by class, which the check before drawing doesn't follow.
fn rules(property: &str) -> String {
    format!("<style>{}</style>", (0..6).map(|i| format!(".c{i}{{{property}:url(#d{i})}}")).collect::<String>())
}

/// Definitions nested in one another, each copied for every user of it.
fn copied(kind: &str, property: &str, users: usize, first: &str) -> String {
    let rects = |i: usize| format!(r#"<rect class="c{i}" width="9" height="9"/>"#).repeat(users);
    let defs: String = (1..6).map(|i| format!(r#"<{kind} id="d{i}" width="9" height="9">{}</{kind}>"#, rects(i - 1))).collect();
    svg(&format!(r#"{}<{kind} id="d0" width="9" height="9">{first}</{kind}>{defs}{}"#, rules(property), rects(5)))
}

/// Markers on every point of a line, each holding the line before: about a billion shapes.
fn marker_bomb() -> String {
    let line = |i: usize| format!(r##"<path marker-mid="url(#k{i})" d="M{}"/>"##, "1 2 3 4 ".repeat(500));
    let markers: String = (1..4).map(|i| format!(r#"<marker id="k{i}">{}</marker>"#, line(i - 1))).collect();
    svg(&format!(r#"<marker id="k0"><path d="M0 0L9 9"/></marker>{markers}{}"#, line(3)))
}

/// Three definitions that use one another. usvg follows them until the stack runs out.
fn loop_of(kind: &str, property: &str) -> String {
    let user = |i: usize| format!(r#"<rect class="c{i}" width="9" height="9"/>"#);
    let defs: String = (0..3).map(|i| format!(r#"<{kind} id="d{i}" width="9" height="9">{}</{kind}>"#, user((i + 1) % 3))).collect();
    svg(&format!("{}{defs}{}", rules(property), user(0)))
}

/// Never ends, and needs no memory.
fn endless() -> String {
    svg(r##"<filter id="f"><feTurbulence baseFrequency=".1" numOctaves="1000000000"/></filter><rect width="800" height="600" filter="url(#f)"/>"##)
}

const SECOND_PANIC: &str = r#"<path d="M0 3 4 4 1 2 3 4" stroke="red" stroke-width="1e30"/>"#;

#[test]
fn hostile_files_cost_a_helper_and_nothing_more() {
    let h = helpers();
    let rect = r#"<rect width="9" height="9"/>"#;
    let text = svg(&format!(r#"<g id="g"><desc>{}</desc></g><text>{}</text>"#, "a".repeat(3_000_000), r##"<tref xlink:href="#g"/>"##.repeat(400)));
    let region = r#"<style>.c2{filter:url(#i3)}</style><g transform="scale(1000)"><circle class="c2" r="9"/></g><filter id="i3" filterUnits="userSpaceOnUse"><feFlood/></filter>"#;
    let cases = [
        ("markers on every point", marker_bomb(), End::Either),
        ("masks copied", copied("mask", "mask", 50, rect), End::Either),
        ("clip paths copied", copied("clipPath", "clip-path", 50, rect), End::Either),
        ("empty clip paths", copied("clipPath", "clip-path", 50, ""), End::Either),
        ("patterns copied", copied("pattern", "fill", 50, rect), End::Either),
        ("mask loop", loop_of("mask", "mask"), End::Death),
        ("clip path loop", loop_of("clipPath", "clip-path"), End::Death),
        ("pattern loop", loop_of("pattern", "fill"), End::Death),
        ("arc 1e60", svg(r#"<path d="M0 0A1e60 1e60 0 1 1 1e60 1e60"/>"#), End::Either),
        ("circles 1e38", svg(&r#"<circle r="1e38"/>"#.repeat(100)), End::Either),
        ("rounded corners 1e37", svg(&r#"<rect width="1e38" height="1e38" rx="1e37"/>"#.repeat(100)), End::Either),
        ("text copied", text, End::Either),
        ("filter region scaled up", svg(region), End::Memory),
        ("endless", endless(), End::Late),
    ];
    for (name, doc, end) in &cases {
        costs_a_helper(&h, name, doc, *end);
    }
}

/// Unoptimised, tiny-skia's own checks stop this one at the first panic.
#[test]
fn a_panic_while_unwinding_costs_a_helper() {
    if cfg!(debug_assertions) {
        let h = helpers();
        assert!(matches!(draw(&h, "stroke 1e30", &svg(SECOND_PANIC)), Err(ContentError::Panic(_))));
        assert_eq!(h.lost(), 0);
    } else {
        costs_a_helper(&helpers(), "stroke 1e30", &format!("<svg {NS}><g><g>{SECOND_PANIC}</g></g></svg>"), End::Death);
    }
    let e = draw(&Helpers::new(PROGRAM, "panics twice"), "panics twice", "<svg/>").unwrap_err();
    assert!(e.to_string().contains("helper died") && e.to_string().contains("83"), "{e}");
}

/// Files that may be refused, drawn or fatal, depending on the machine and the build. What counts is
/// that an answer comes, and that pictures go on being drawn.
#[test]
fn whatever_else_a_file_does_an_answer_comes() {
    let h = helpers();
    let levels: String = (1..7).map(|i| format!(r#"<g id="l{i}">{}</g>"#, format!(r##"<use href="#l{}"/>"##, i - 1).repeat(10))).collect();
    let cases = [
        ("miter-clip", svg(r#"<path d="M0 0L400 1L0 2" stroke="red" stroke-width="9" stroke-linejoin="miter-clip" stroke-miterlimit="1e9"/>"#)),
        ("far curve in a mask", svg(r##"<mask id="m"><rect width="800" height="600" fill="white"/></mask><g mask="url(#m)" transform="scale(10)"><path fill="none" stroke="red" d="M0 0C490000 9 9 490000 490000 490000"/></g>"##)),
        ("six levels of ten", svg(&format!(r##"<defs><g id="l0"><path d="M0 0L9 9L3 7z" stroke="red"/></g>{levels}</defs><use href="#l6"/>"##))),
        ("five levels of ten", svg(&format!(r##"<defs><g id="l0"><path d="M0 0L9 9L3 7z" stroke="red"/></g>{levels}</defs><use href="#l5"/>"##))),
        ("gradients copied", svg(&format!(r##"{}<linearGradient id="d0">{}</linearGradient>{}"##, rules("fill"), r#"<stop offset="0.5"/>"#.repeat(20_000), r#"<rect class="c0" width="9" height="9"/>"#.repeat(20_000)))),
    ];
    for (name, doc) in &cases {
        let _ = draw(&h, name, doc);
        assert!(draw(&h, "  and then", &svg(r#"<rect width="80" height="60" fill="red"/>"#)).is_ok(), "{name}");
    }
}

#[test]
fn ordinary_pictures_are_the_same_as_when_drawn_here() {
    let h = helpers();
    let shapes = |n: usize, style: &str| -> String { (0..n).map(|i| format!(r#"<path {style} d="M{} {}h9v9a4.5 4.5 0 0 1-9 0z"/>"#, i % 80 * 10, i / 80 * 10)).collect() };
    let arrow = r##"<marker id="a" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="8" markerHeight="8" orient="auto"><path d="M0 0L10 5L0 10z" fill="red"/></marker>"##;
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let map: String = (0..300).map(|i| format!(r#"<path d="M{} {}l90000 20000l-30000 70000z"/>"#, 1_700_000 + i % 20 * 40_000, 5_400_000 + i / 20 * 40_000)).collect();
    let cases = [
        ("icon", r#"viewBox="0 0 24 24" width="24" height="24""#, r#"<path d="M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5" fill="none" stroke="red" stroke-width="2" stroke-linejoin="round"/>"#.to_string()),
        ("arrows", r#"width="400" height="300""#, format!(r##"{arrow}{}"##, (0..50).map(|i| format!(r##"<path d="M{i} 20C 30.5 40.25, 60.125 80, {} 200.5" fill="none" stroke="red" marker-end="url(#a)"/>"##, 390 - i)).collect::<String>())),
        ("pattern", r#"width="200" height="150""#, r##"<pattern id="p" width="20" height="20" patternUnits="userSpaceOnUse"><rect width="15" height="15" fill="red"/></pattern><rect width="200" height="150" fill="url(#p)"/>"##.into()),
        ("mask and clip path", r#"width="200" height="150""#, r##"<mask id="m"><rect width="100" height="150" fill="white" opacity=".7"/></mask><clipPath id="c"><circle cx="70" cy="70" r="60"/></clipPath><g mask="url(#m)"><rect width="200" height="150" fill="red" clip-path="url(#c)"/></g>"##.into()),
        ("gradient and blur", r#"width="200" height="150""#, r##"<linearGradient id="g"><stop stop-color="red"/><stop offset="1" stop-color="blue" stop-opacity=".3"/></linearGradient><filter id="f"><feGaussianBlur stdDeviation="3"/></filter><rect x="20" y="20" width="160" height="110" fill="url(#g)" filter="url(#f)"/>"##.into()),
        ("text", r#"width="200" height="50""#, r#"<text x="5" y="30" font-family="serif" font-size="20" fill="red">Kia ora <tspan font-weight="bold">whānau</tspan></text>"#.into()),
        ("embedded image", r#"width="50" height="50""#, format!(r#"<rect width="50" height="50" fill="red"/><image href="data:image/png;base64,{png}" width="20" height="20"/>"#)),
        ("4000 shapes", r#"width="200" height="150" viewBox="0 0 800 600""#, shapes(4_000, r#"fill="red""#)),
        ("map in metres", r#"width="400" height="300" viewBox="1700000 5400000 800000 600000""#, format!(r#"<g fill="red" stroke="black" stroke-width="2000">{map}</g>"#)),
    ];
    for (name, size, body) in &cases {
        let doc = format!("<svg {NS} {size}>{body}</svg>");
        let there = draw(&h, name, &doc).expect(name);
        let here = render_svg_image_unprotected(doc.as_bytes()).expect(name);
        assert_eq!((there.width_px, there.height_px, there.image.width, there.image.height), (here.width_px, here.height_px, here.image.width, here.image.height), "{name}");
        assert!(there.image.pixels == here.image.pixels, "{name}: pixels differ");
        assert!(there.image.pixels.chunks_exact(4).any(|p| p[0] > 150 && p[1] < 60 && p[3] > 60), "{name}: nothing red was drawn");
    }
    // Refusals are the same too, and cost nothing.
    for doc in ["<svg <<<>>>", "<!DOCTYPE svg><svg/>", r#"<svg xmlns="http://www.w3.org/2000/svg" width="1e9" height="1e9"/>"#] {
        assert_eq!(draw(&h, "refused", doc).unwrap_err(), render_svg_image_unprotected(doc.as_bytes()).unwrap_err());
    }
    assert_eq!(h.lost(), 0);
}

#[test]
fn helpers_are_few_shared_and_ended() {
    let h = helpers();
    std::thread::scope(|s| {
        for _ in 0..12 {
            s.spawn(|| draw(&h, "at once", &svg(r#"<rect width="80" height="60" fill="red"/>"#)).unwrap());
        }
    });
    let ids = h.ids();
    assert!((1..=limits::MAX_SVG_HELPERS).contains(&ids.len()), "{ids:?}");
    draw(&h, "later", &svg("")).unwrap();
    assert_eq!(h.ids(), ids, "a helper is used again");
    assert!(ids.iter().all(|id| running(*id)));
    #[cfg(target_os = "linux")]
    {
        // One ended from outside while idle is replaced, and isn't the document's fault.
        assert!(Command::new("kill").args(["-9", &ids[0].to_string()]).status().unwrap().success());
        let t = Instant::now();
        // The main thread can be gone before the others are.
        while std::fs::read_dir(format!("/proc/{}/task", ids[0])).unwrap().count() > 1 || !std::fs::read_to_string(format!("/proc/{}/stat", ids[0])).unwrap().contains(") Z") {
            assert!(t.elapsed() < SOON);
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..2 {
            draw(&h, "after a kill", &svg("")).unwrap();
        }
        assert_eq!(h.lost(), 0);
    }
    let ids = h.ids();
    drop(h);
    assert!(!ids.iter().any(|id| running(*id)), "none is left behind");
}

/// Whether a process is there. One that has ended but hasn't been waited for isn't.
fn running(id: u32) -> bool {
    if cfg!(target_os = "linux") {
        return std::fs::read_to_string(format!("/proc/{id}/stat")).is_ok_and(|s| !s.contains(") Z"));
    }
    let id = id.to_string();
    if cfg!(windows) {
        let out = Command::new("tasklist").args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {id}")]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{id}\""))
    } else {
        let out = Command::new("ps").args(["-o", "stat=", "-p", &id]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }
}

/// The app never drops its pool, and may be killed. Either way the pipe closes, which is all it takes.
#[test]
fn an_idle_helper_ends_when_the_app_does() {
    use std::io::BufRead;
    for how in ["app quits", "app is killed"] {
        let mut app = Command::new(PROGRAM).arg(how).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(app.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let id: u32 = line.trim().parse().unwrap();
        if how == "app is killed" {
            assert!(running(id), "there was a helper");
            app.kill().unwrap();
        }
        app.wait().unwrap();
        let t = Instant::now();
        while running(id) {
            // Sooner than it would have been ended for having nothing to do, had the app lived.
            assert!(t.elapsed() < limits::SVG_HELPER_IDLE, "{how}: the helper is still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn nothing_piles_up() {
    let out = Command::new(PROGRAM).arg("app draws a lot").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nothing left behind\n", "{}", String::from_utf8_lossy(&out.stderr));
}

/// One document asks for many slow pictures at once, then another for one.
#[test]
fn documents_take_turns() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const MANY: usize = 14;
    let h = Helpers::new(PROGRAM, "slow");
    let (greedy, other) = (new_render_owner(), new_render_owner());
    let done = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..MANY {
            s.spawn(|| {
                set_render_owner(greedy);
                h.draw(b"<svg/>").unwrap();
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
        while done.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        set_render_owner(other);
        h.draw(b"<svg/>").unwrap();
        let before = done.load(Ordering::SeqCst);
        println!("{before} of {MANY} came first");
        // It's next but one at worst, and two are drawn at once. The rest is room for a slow machine.
        assert!(before <= MANY / 2 + 1, "{before} of {MANY} came first");
    });
}

/// As many threads as the app has asking at once, with some of the worst among ordinary pictures.
#[test]
fn everyone_gets_an_answer_when_many_ask_at_once() {
    let h = helpers();
    let good = svg(r#"<rect width="80" height="60" fill="red"/>"#);
    let bad = [loop_of("mask", "mask"), svg(r#"<path d="M0 0A1e60 1e60 0 1 1 1e60 1e60"/>"#), loop_of("pattern", "fill"), endless()];
    // Local images, web images and a print, each a document of its own. No document has so many bad
    // pictures that it's refused.
    let owners = [(new_render_owner(), 4), (new_render_owner(), 6), (new_render_owner(), 1)];
    std::thread::scope(|s| {
        for (n, owner) in owners.iter().flat_map(|(owner, threads)| (0..*threads).map(move |_| *owner)).enumerate() {
            let (h, good, bad) = (&h, &good, &bad);
            s.spawn(move || {
                set_render_owner(owner);
                for i in 0..12 {
                    if i == n && n % 2 == 0 {
                        assert!(h.draw(bad[n / 2 % 4].as_bytes()).is_err());
                    }
                    let image = h.draw(good.as_bytes()).unwrap().image;
                    assert_eq!(image.pixels[..4], [255, 0, 0, 255]);
                }
            });
        }
    });
    assert_eq!(h.lost(), 6);
    assert!(h.ids().len() <= limits::MAX_SVG_HELPERS);
}

#[test]
fn helpers_with_nothing_to_do_are_ended() {
    let h = helpers();
    draw(&h, "one", &svg("")).unwrap();
    assert_eq!(h.ids().len(), 1);
    let t = Instant::now();
    while !h.ids().is_empty() {
        assert!(t.elapsed() < limits::SVG_HELPER_IDLE + SOON);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(t.elapsed() + Duration::from_secs(1) > limits::SVG_HELPER_IDLE, "kept for a while first");
    draw(&h, "another", &svg("")).unwrap();
}

/// Without the app, as when it has crashed.
#[test]
fn a_helper_ends_without_being_told_to() {
    use std::io::{Read, Write};
    let start = || {
        let mut child = Command::new(PROGRAM).arg(worker::FLAG).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let mut hello = [0; 17];
        child.stdout.as_mut().unwrap().read_exact(&mut hello).unwrap();
        child
    };
    let ended = |mut child: std::process::Child, within: Duration| {
        let t = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status.code();
            }
            assert!(t.elapsed() < within, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut idle = start();
    drop(idle.stdin.take());
    assert_eq!(ended(idle, SOON), Some(0), "its input closed");

    let mut busy = start();
    let (doc, input) = (endless(), busy.stdin.as_mut().unwrap());
    input.write_all(&(doc.len() as u32).to_le_bytes()).unwrap();
    input.write_all(doc.as_bytes()).unwrap();
    assert_eq!(ended(busy, limits::SVG_HELPER_DEADLINE + SOON), Some(82), "its picture took too long");
}

#[test]
fn a_reply_that_makes_no_sense_is_only_a_picture_that_fails() {
    for (arg, why) in [
        ("leaves", "helper died"),
        ("short", "helper died"),
        ("too long", "reply was refused"),
        ("wrong size", "reply was refused"),
        ("long message", "reply was refused"),
        ("silent", "too long to render"),
        ("half a reply", "too long to render"),
    ] {
        let h = Helpers::new(PROGRAM, arg);
        let e = draw(&h, arg, &svg("")).unwrap_err().to_string();
        assert!(e.contains(why), "{arg}: {e}");
        assert_eq!((h.lost(), h.ids().len()), (1, 0), "{arg}");
    }
    // Something else entirely, or nothing at all. That isn't the document's fault, and isn't tried for ever.
    for (program, arg) in [(PROGRAM, "no hello"), (PROGRAM, "leaves before hello"), ("/no/such/program", "")] {
        let h = Helpers::new(program, arg);
        for _ in 0..limits::MAX_FAILED_STARTS {
            assert!(draw(&h, "not a helper", &svg("")).unwrap_err().to_string().contains("didn't start"));
        }
        assert!(draw(&h, "not a helper", &svg("")).unwrap_err().to_string().contains("doesn't start"));
        assert_eq!(h.lost(), 0);
    }
}

/// More than a pipe holds, to a helper that takes none of it.
#[test]
fn a_helper_that_never_reads_does_not_hold_up_the_app() {
    let h = Helpers::new(PROGRAM, "never reads");
    assert_eq!(draw(&h, "never reads", &" ".repeat(limits::MAX_SVG_IMAGE_BYTES)).unwrap_err(), ContentError::Timeout);
    assert_eq!((h.lost(), h.ids().len()), (1, 0));
}

#[test]
fn one_document_can_only_cost_so_many_helpers() {
    let h = helpers();
    let (hostile, other) = (new_render_owner(), new_render_owner());
    let (bad, good) = (svg(r#"<path d="M0 0A1e60 1e60 0 1 1 1e60 1e60"/>"#), svg(""));
    set_render_owner(hostile);
    for i in 0..limits::MAX_LOST_HELPERS_PER_DOCUMENT {
        assert!(h.draw(good.as_bytes()).is_ok(), "{i}: still allowed");
        assert!(h.draw(bad.as_bytes()).is_err());
    }
    let ids = h.ids();
    for doc in [&good, &bad] {
        assert!(h.draw(doc.as_bytes()).unwrap_err().to_string().contains("too many of this document's"));
    }
    assert_eq!((h.lost(), h.ids()), (limits::MAX_LOST_HELPERS_PER_DOCUMENT, ids), "no helper was asked");
    set_render_owner(other);
    assert!(h.draw(good.as_bytes()).is_ok(), "another document isn't affected");
}

/// Someone mending a picture gets it back without closing the document.
#[test]
fn a_document_is_forgiven_after_a_while() {
    let window = Duration::from_secs(10);
    let h = Helpers::with_loss_window(PROGRAM, worker::FLAG, window);
    set_render_owner(new_render_owner());
    let t = Instant::now();
    for _ in 0..limits::MAX_LOST_HELPERS_PER_DOCUMENT {
        assert!(h.draw(loop_of("mask", "mask").as_bytes()).is_err());
    }
    while h.draw(svg("").as_bytes()).is_err() {
        assert!(t.elapsed() < window + SOON);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(t.elapsed() >= window, "refused until the first loss was old enough");
}

/// This test never says how to draw, as an app that forgot to call `worker::start_up` wouldn't.
#[test]
fn nothing_is_drawn_until_a_program_says_how() {
    assert!(render_svg_image(svg("").as_bytes()).unwrap_err().to_string().contains("no drawing helper"));
}

#[test]
fn a_program_starts_itself_even_if_its_file_has_gone() {
    // A copy, because on Linux it deletes itself first.
    let copy = std::env::temp_dir().join(format!("mdv-svg-helper-{}{}", std::process::id(), std::env::consts::EXE_SUFFIX));
    std::fs::copy(PROGRAM, &copy).unwrap();
    let t = Instant::now();
    let out = loop {
        match Command::new(&copy).arg("app").output() {
            // Another test was starting a process while this one was still writing the file.
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && t.elapsed() < SOON => std::thread::sleep(Duration::from_millis(20)),
            out => break out,
        }
    };
    let _ = std::fs::remove_file(&copy);
    let out = out.unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "16 x 12\n", "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn the_allocator_counts_right_and_ends_the_process_at_its_limit() {
    for over in ["bit by bit", "new", "zeroed", "vast", "grown"] {
        let out = Command::new(PROGRAM).args(["count", over]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "sums are right\n", "{over}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(81), "{over}");
    }
}
