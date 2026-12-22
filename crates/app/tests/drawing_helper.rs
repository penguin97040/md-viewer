//! The app's own executable, started the way it starts itself to draw a document's SVG images. The same
//! first call in `main` that makes it a helper is what has the app use helpers, so this proves both.

use mdv_content::pool::Helpers;
use mdv_content::{worker, ContentError};

const NS: &str = r#"xmlns="http://www.w3.org/2000/svg""#;

#[test]
fn the_app_draws_svg_images_as_a_helper() {
    let h = Helpers::new(env!("CARGO_BIN_EXE_md-viewer"), worker::FLAG);
    let good = format!(r#"<svg {NS} width="8" height="6"><rect width="8" height="6" fill="red"/></svg>"#);
    let draws = || {
        let image = h.draw(good.as_bytes()).expect("drawn").image;
        assert_eq!((image.width, image.height, &image.pixels[..4]), (16, 12, &[255, 0, 0, 255][..]));
    };
    draws();
    assert_eq!(h.lost(), 0);

    // Its memory is limited, which only works if the app declares the allocator.
    let region = format!(r##"<svg {NS} width="800" height="600"><g transform="scale(1000)"><circle r="9" filter="url(#f)"/></g><filter id="f" filterUnits="userSpaceOnUse"><feFlood/></filter></svg>"##);
    let e = h.draw(region.as_bytes()).unwrap_err();
    assert!(matches!(&e, ContentError::TooLarge(m) if m.contains("used too much memory")), "{e}");
    assert_eq!(h.lost(), 1);
    draws();
}

/// Save as PDF, from the call the app makes. The pictures that end a helper are counted against the job,
/// not against the document or the next job.
#[test]
fn a_pdf_gets_its_svg_images_from_a_helper() {
    use mdv_print::{PrintJob, PrintOptions, PrintState};
    mdv_content::pool::use_helper_program(env!("CARGO_BIN_EXE_md-viewer"));
    let dir = std::env::temp_dir().join(format!("mdv-print-helper-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("good.svg"), format!(r#"<svg {NS} width="8" height="6"><rect width="8" height="6" fill="red"/></svg>"#)).unwrap();
    // A loop of masks, which overflows the stack of whatever draws it. A different one each time.
    let bad = |i: usize| format!(r##"<svg {NS} width="{}" height="9"><style>.a{{mask:url(#a)}}.b{{mask:url(#b)}}.c{{mask:url(#c)}}</style><mask id="a"><rect class="b" width="9" height="9"/></mask><mask id="b"><rect class="c" width="9" height="9"/></mask><mask id="c"><rect class="a" width="9" height="9"/></mask><rect class="a" width="9" height="9"/></svg>"##, i + 9);
    let allowed = mdv_content::limits::MAX_LOST_HELPERS_PER_DOCUMENT;
    for i in 0..allowed {
        std::fs::write(dir.join(format!("bad{i}.svg")), bad(i)).unwrap();
    }
    let print = |name: &str, text: String| {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let doc = std::sync::Arc::new(mdv_reader::doc::Document::load(&path).unwrap());
        let job = PrintJob::start(doc, PrintOptions::default(), dir.join(name).with_extension("pdf"));
        let t = std::time::Instant::now();
        loop {
            match job.state() {
                PrintState::Running { .. } => assert!(t.elapsed().as_secs() < 300),
                PrintState::Done { report, .. } => return report.failed_images,
                PrintState::Failed(e) => panic!("{e}"),
                PrintState::Cancelled => panic!("cancelled"),
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let good = "![](good.svg)\n\n";
    assert_eq!(print("one.md", good.into()), 0, "drawn");
    let bads: String = (0..allowed).map(|i| format!("![](bad{i}.svg)\n\n")).collect();
    assert_eq!(print("two.md", bads + good), allowed + 1, "the last is refused, though there's nothing wrong with it");
    assert_eq!(print("three.md", good.into()), 0, "another job starts afresh");
    std::fs::remove_dir_all(&dir).unwrap();
}
