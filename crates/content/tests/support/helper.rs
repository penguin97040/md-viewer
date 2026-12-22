//! A program for the tests to start as a drawing helper: a real one, or one that misbehaves in the way
//! its argument says. Never shipped.

use std::io::{Read, Write};
use std::time::Duration;

use mdv_content::pool::Helpers;
use mdv_content::{alloc, worker};

#[global_allocator]
static ALLOCATOR: alloc::Limited = alloc::Limited;

fn say(bytes: &[u8]) {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes).unwrap();
    out.flush().unwrap();
}

/// Reads one whole request.
fn request() {
    let mut len = [0; 4];
    let mut input = std::io::stdin().lock();
    if input.read_exact(&mut len).is_err() {
        std::process::exit(0);
    }
    std::io::copy(&mut input.take(u32::from_le_bytes(len) as u64), &mut std::io::sink()).unwrap();
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    let hello = b"mdv-svg-helper 1\n";
    let ok = |numbers: [u32; 5]| [&[0][..], &numbers.map(u32::to_le_bytes).concat()].concat();
    let one = 1f32.to_bits();
    match arg.as_str() {
        worker::FLAG => worker::serve(),
        "count" => count(&std::env::args().nth(2).unwrap_or_default()),
        "app" => app(),
        "app quits" => {
            app_with_an_idle_helper();
            std::process::exit(0);
        }
        "app is killed" => {
            app_with_an_idle_helper();
            std::thread::sleep(Duration::from_secs(300));
        }
        #[cfg(target_os = "linux")]
        "app draws a lot" => leaves_nothing_behind(),
        "no hello" => say(b"Usage: another program\n"),
        "silent" => {
            say(hello);
            request();
            std::thread::sleep(Duration::from_secs(60));
        }
        "panics twice" => {
            struct Again;
            impl Drop for Again {
                fn drop(&mut self) {
                    panic!("again");
                }
            }
            say(hello);
            request();
            worker::end_on_second_panic();
            let _again = Again;
            panic!("once");
        }
        "leaves before hello" => {}
        "never reads" => {
            say(hello);
            std::thread::sleep(Duration::from_secs(60));
        }
        "half a reply" => {
            say(hello);
            request();
            say(&[&ok([one, one, 2, 2, 16])[..], b"abc"].concat());
            std::thread::sleep(Duration::from_secs(60));
        }
        // Half a second for each picture, whatever it is.
        "slow" => {
            say(hello);
            loop {
                request();
                std::thread::sleep(Duration::from_millis(500));
                say(&[&ok([one, one, 1, 1, 4])[..], b"abcd"].concat());
            }
        }
        "leaves" => {
            say(hello);
            request();
        }
        "short" => {
            say(hello);
            request();
            say(&[&ok([one, one, 2, 2, 16])[..], b"abc"].concat());
        }
        "too long" => {
            say(hello);
            request();
            say(&ok([one, one, 2, 2, u32::MAX]));
            std::thread::sleep(Duration::from_secs(60));
        }
        "wrong size" => {
            say(hello);
            request();
            say(&ok([one, one, 60_000, 60_000, 16]));
            std::thread::sleep(Duration::from_secs(60));
        }
        "long message" => {
            say(hello);
            request();
            say(&[7, 255, 255, 255, 127]);
            std::thread::sleep(Duration::from_secs(60));
        }
        _ => std::process::exit(2),
    }
}

/// Does what the app does: starts up, and has a picture drawn by a copy of itself.
fn app() {
    assert!(!worker::start_up());
    if cfg!(target_os = "linux") {
        // An update can replace the file while the app runs.
        std::fs::remove_file(std::env::current_exe().unwrap()).unwrap();
    }
    let image = mdv_content::render_svg_image(br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="6"/>"#).unwrap().image;
    say(format!("{} x {}\n", image.width, image.height).as_bytes());
}

const PICTURE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="6"/>"#;

/// Has something drawn, and says which process did it.
fn app_with_an_idle_helper() {
    let helpers = Helpers::new(std::env::current_exe().unwrap(), worker::FLAG);
    helpers.draw(PICTURE).unwrap();
    say(format!("{}\n", helpers.ids()[0]).as_bytes());
    std::mem::forget(helpers); // The app never drops its own.
}

/// Processes, threads and open files don't pile up, whether pictures are drawn or lost.
#[cfg(target_os = "linux")]
fn leaves_nothing_behind() {
    let me = std::process::id().to_string();
    let entries = |dir: &str| std::fs::read_dir(dir).unwrap().count();
    let children = || {
        let stat = |e: std::io::Result<std::fs::DirEntry>| std::fs::read_to_string(e.ok()?.path().join("stat")).ok();
        // The parent is the second field after the name, which is in brackets. A zombie has one too.
        std::fs::read_dir("/proc").unwrap().filter_map(stat).filter(|s| s.rsplit(") ").next().and_then(|s| s.split(' ').nth(1)) == Some(&me)).count()
    };
    let (files, threads) = (entries("/proc/self/fd"), entries("/proc/self/task"));
    let exe = std::env::current_exe().unwrap();
    let (good, bad) = (Helpers::new(&exe, worker::FLAG), Helpers::new(&exe, "short"));
    for _ in 0..60 {
        mdv_content::set_render_owner(mdv_content::new_render_owner());
        good.draw(PICTURE).unwrap();
        bad.draw(PICTURE).unwrap_err();
    }
    assert_eq!((good.ids().len(), bad.ids().len(), bad.lost()), (1, 0, 60));
    assert_eq!(children(), 1, "the lost ones have been waited for");
    // Two pipes for the helper that's left, and a timekeeper for each.
    assert!(entries("/proc/self/fd") <= files + 2, "{files} files, then {}", entries("/proc/self/fd"));
    assert!(entries("/proc/self/task") <= threads + 2, "{threads} threads, then {}", entries("/proc/self/task"));
    say(b"nothing left behind\n");
}

/// Checks the allocator's sums, then goes over the limit in one of several ways, which should end the
/// process.
fn count(over: &str) {
    const MB: isize = 1 << 20;
    let big = std::hint::black_box(vec![1u8; 9 << 20]);
    assert_eq!(alloc::held(), 0, "nothing is counted without a limit");
    assert!(alloc::limit(64 << 20));
    drop(big);
    let start = alloc::held();
    assert!((-10 * MB..=-8 * MB).contains(&start), "freeing what came before still counts: {start}");
    let near = |held: isize, what: &str| assert!((alloc::held() - start - held).abs() < MB / 8, "{what}: {}", alloc::held() - start);

    let mut v: Vec<u8> = std::hint::black_box(Vec::with_capacity(1 << 20));
    near(MB, "alloc");
    v.resize(1 << 20, 1);
    v.reserve_exact(3 << 20);
    near(4 * MB, "grown");
    v.shrink_to_fit();
    near(MB, "shrunk");
    let zeroed = std::hint::black_box(vec![0u8; 5 << 20]);
    near(6 * MB, "zeroed");
    drop(zeroed);
    drop(v);
    near(0, "freed");
    // Memory for whole pages has to start on one, and is counted like any other.
    #[derive(Clone)]
    #[repr(align(4096))]
    struct Page([u8; 4096]);
    let mut pages = std::hint::black_box(vec![Page([1; 4096]); 256]);
    near(MB, "aligned");
    pages.reserve_exact(768);
    near(4 * MB, "aligned, grown");
    assert!(pages.as_ptr() as usize % 4096 == 0 && pages.iter().all(|p| p.0 == [1; 4096]));
    drop(pages);
    near(0, "aligned, freed");
    // Each tiny one costs the system more than its size.
    let tiny: Vec<Box<u8>> = (0..1 << 16).map(|i| Box::new(i as u8)).collect();
    assert!(alloc::held() - start > (tiny.len() * (8 + 16)) as isize, "tiny");
    drop(tiny);
    near(0, "tiny, freed");
    // Many times the limit in all, but never at once.
    for _ in 0..1_000 {
        drop(std::hint::black_box(vec![0u8; 10 << 20]));
    }
    near(0, "over and over");
    say(b"sums are right\n");

    match over {
        "new" => drop(std::hint::black_box(vec![1u8; 100 << 20])),
        "zeroed" => drop(std::hint::black_box(vec![0u8; 100 << 20])),
        "vast" => drop(std::hint::black_box(Vec::<u8>::with_capacity(isize::MAX as usize))),
        // 45 MB fits, but not beside the 30 MB it might be copied from.
        "grown" => {
            let mut v = std::hint::black_box(vec![1u8; 30 << 20]);
            v.reserve_exact(15 << 20);
        }
        _ => {
            let mut held = Vec::new();
            for _ in 0..200 {
                held.push(std::hint::black_box(vec![0u8; 1 << 20]));
            }
        }
    }
    say(b"still here\n");
}
