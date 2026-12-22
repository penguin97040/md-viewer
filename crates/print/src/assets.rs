//! What the layout asks for that is not text: maths, diagrams and images. Everything here runs on
//! the print thread. Nothing is fetched from the network: web images stay held, as on screen.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdv_content::{render_math, render_mermaid, ContentTheme, DiagramOptions, MathOptions, RenderedAsset};
use mdv_reader::layout::{AssetBox, Assets, ImageState};
use mdv_reader::model::ImageSource;
use mdv_reader::paths;

const MAX_IMAGE_BYTES: u64 = 25 << 20;
const MAX_IMAGE_SIDE: u32 = 16_384;
/// Decoded size of one image, as on screen. A small PNG can claim 16,384 x 16,384 pixels, which is 1 GB.
const MAX_DECODED_BYTES: u64 = 400 << 20;
/// Image files held for one job. Half of what decoded images may take on screen, because the PDF is
/// built in memory beside them. Past this, images fail as unreadable ones do.
const MAX_HELD_BYTES: usize = 512 << 20;
/// Rendered SVG text kept before older entries are dropped and redrawn on demand.
const SVG_BUDGET: usize = 192 << 20;
/// Body text colour in print, `--text` in the print block of style.css.
pub const PRINT_TEXT: u32 = 0x1f2328;

#[derive(Clone, Copy)]
pub enum RasterKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

pub enum Source {
    Math { src: String, display: bool, size: f32 },
    Mermaid { src: String },
}

pub enum Item {
    Svg { source: Source, svg: Option<Arc<RenderedAsset>>, w: f32, h: f32, baseline: f32 },
    Raster { bytes: Arc<Vec<u8>>, kind: RasterKind, w: f32, h: f32 },
    Failed(String),
}

#[derive(Default)]
pub struct Store {
    pub items: HashMap<u64, Item>,
    svg_bytes: usize,
    raster_bytes: usize,
    pub failed_math: usize,
    pub failed_diagrams: usize,
    pub failed_images: usize,
    pub held_web_images: usize,
}

fn key_of<T: Hash>(v: T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl Store {
    /// The picture for a key, redrawing it if it was dropped to save memory.
    pub fn svg(&mut self, key: u64) -> Option<Arc<RenderedAsset>> {
        let (src_math, src_diagram) = match self.items.get(&key)? {
            Item::Svg { svg: Some(s), .. } => return Some(s.clone()),
            Item::Svg { source: Source::Math { src, display, size }, .. } => (Some((src.clone(), *display, *size)), None),
            Item::Svg { source: Source::Mermaid { src }, .. } => (None, Some(src.clone())),
            _ => return None,
        };
        let asset = match (src_math, src_diagram) {
            (Some((s, d, z)), _) => render_math(&s, d, &math_opts(z)).ok()?,
            (_, Some(s)) => render_mermaid(&s, &diagram_opts()).ok()?,
            _ => return None,
        };
        let arc = Arc::new(asset);
        self.hold(key, arc.clone());
        Some(arc)
    }

    /// Whether an image can be held without passing the limit for the whole job.
    fn fits(&self, bytes: &[u8]) -> bool {
        self.raster_bytes + bytes.len() <= MAX_HELD_BYTES
    }

    fn hold(&mut self, key: u64, asset: Arc<RenderedAsset>) {
        if self.svg_bytes > SVG_BUDGET {
            for it in self.items.values_mut() {
                if let Item::Svg { svg, .. } = it {
                    *svg = None;
                }
            }
            self.svg_bytes = 0;
        }
        self.svg_bytes += asset.svg.len();
        if let Some(Item::Svg { svg, .. }) = self.items.get_mut(&key) {
            *svg = Some(asset);
        }
    }
}

type Raster = (Vec<u8>, RasterKind, f32, f32);

/// Where an image comes from. Two addresses for one file, such as `a.png?1` and `a.png?2`, are the
/// same origin, so that the file is held once.
#[derive(Hash)]
enum Origin<'a> {
    Web(&'a str),
    File(PathBuf),
    /// A local address that may not be read.
    Refused(&'a str),
    Data(&'a str),
}

fn math_opts(size: f32) -> MathOptions {
    MathOptions { theme: ContentTheme::Print, font_size: size * 1.1, text_color: Some(PRINT_TEXT) }
}

fn diagram_opts() -> DiagramOptions {
    DiagramOptions { theme: ContentTheme::Light, font_size: 16.0, text_color: None }
}

pub struct PrintAssets<'a> {
    pub store: &'a RefCell<Store>,
    pub document: Option<&'a Path>,
    pub web_images: bool,
}

impl PrintAssets<'_> {
    fn svg_box(&self, key: u64, make: impl FnOnce() -> (Source, Result<RenderedAsset, String>)) -> Option<AssetBox> {
        if let Some(it) = self.store.borrow().items.get(&key) {
            return match it {
                Item::Svg { w, h, baseline, .. } => Some(AssetBox { width: *w, height: *h, baseline: *baseline, key }),
                _ => None,
            };
        }
        let (source, result) = make();
        let mut s = self.store.borrow_mut();
        match result {
            Ok(a) => {
                let (w, h, baseline) = (a.width_px, a.height_px, a.baseline_px);
                s.items.insert(key, Item::Svg { source, svg: None, w, h, baseline });
                s.hold(key, Arc::new(a));
                Some(AssetBox { width: w, height: h, baseline, key })
            }
            Err(e) => {
                match source {
                    Source::Math { .. } => s.failed_math += 1,
                    Source::Mermaid { .. } => s.failed_diagrams += 1,
                }
                s.items.insert(key, Item::Failed(e));
                None
            }
        }
    }

    fn failure(&self, key: u64) -> Option<String> {
        match self.store.borrow().items.get(&key) {
            Some(Item::Failed(e)) => Some(e.clone()),
            _ => None,
        }
    }
}

impl Assets for PrintAssets<'_> {
    fn math(&self, src: &str, display: bool, font_size: f32) -> Option<AssetBox> {
        let key = key_of(("m", src, display, font_size.to_bits()));
        self.svg_box(key, || (Source::Math { src: src.to_string(), display, size: font_size }, render_math(src, display, &math_opts(font_size)).map_err(|e| e.to_string())))
    }

    fn mermaid(&self, src: &str) -> Option<AssetBox> {
        let key = key_of(("d", src));
        self.svg_box(key, || (Source::Mermaid { src: src.to_string() }, render_mermaid(src, &diagram_opts()).map_err(|e| e.to_string())))
    }

    fn math_error(&self, src: &str, display: bool, font_size: f32) -> Option<String> {
        self.failure(key_of(("m", src, display, font_size.to_bits())))
    }

    fn mermaid_error(&self, src: &str) -> Option<String> {
        self.failure(key_of(("d", src)))
    }

    fn image(&self, source: &ImageSource) -> ImageState {
        let origin = match source {
            // Printing fetches nothing. A web image the reader agreed to load and that has arrived
            // is printed; any other is held, as it is on screen.
            ImageSource::Web(u) if self.web_images && mdv_webimage::cached(u).is_some() => Origin::Web(u),
            ImageSource::Web(_) => {
                // Counted once per distinct address by the caller's totals.
                self.store.borrow_mut().held_web_images += 1;
                return ImageState::Failed;
            }
            // The same check as on screen comes before anything touches the file system.
            ImageSource::Local(p) => self.document.and_then(|doc| paths::resolve(doc, p).ok()).map_or(Origin::Refused(p), Origin::File),
            ImageSource::Data(d) => Origin::Data(d),
        };
        let key = key_of(&origin);
        if let Some(it) = self.store.borrow().items.get(&key) {
            return match it {
                Item::Raster { w, h, .. } => ImageState::Ready { width: *w, height: *h, key },
                _ => ImageState::Failed,
            };
        }
        let loaded = load_image(&origin);
        let mut s = self.store.borrow_mut();
        match loaded {
            Some((bytes, kind, w, h)) if s.fits(&bytes) => {
                s.raster_bytes += bytes.len();
                s.items.insert(key, Item::Raster { bytes: Arc::new(bytes), kind, w, h });
                ImageState::Ready { width: w, height: h, key }
            }
            _ => {
                s.failed_images += 1;
                s.items.insert(key, Item::Failed("image could not be read".into()));
                ImageState::Failed
            }
        }
    }
}

fn load_image(origin: &Origin) -> Option<Raster> {
    let bytes = match origin {
        Origin::Web(url) => mdv_webimage::cached(url)?.data.clone(),
        Origin::File(path) => {
            if !paths::is_image_path(path) {
                return None;
            }
            let meta = std::fs::metadata(path).ok()?;
            if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES {
                return None;
            }
            std::fs::read(path).ok()?
        }
        Origin::Refused(_) => return None,
        Origin::Data(d) => base64(d.split_once(',')?.1)?,
    };
    let as_png = |img: image::DynamicImage| {
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).ok()?;
        Some(out)
    };
    if bytes.first() == Some(&b'<') || bytes.starts_with(b"\xef\xbb\xbf") {
        // SVG: drawn to pixels the same way as on screen, so that the same limits apply.
        let svg = mdv_content::render_svg_image(&bytes).ok()?;
        let buf = image::RgbaImage::from_raw(svg.image.width, svg.image.height, svg.image.pixels)?;
        return Some((as_png(buf.into())?, RasterKind::Png, svg.width_px, svg.height_px));
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().ok()?;
    let format = reader.format()?;
    // The formats a document can reach on screen, and the same limit on what one can claim to be.
    use image::ImageFormat as F;
    if !matches!(format, F::Png | F::Jpeg | F::Gif | F::WebP | F::Bmp | F::Ico) {
        return None;
    }
    let (w, h) = reader.into_dimensions().ok()?;
    if w == 0 || h == 0 || w > MAX_IMAGE_SIDE || h > MAX_IMAGE_SIDE || w as u64 * h as u64 * 4 > MAX_DECODED_BYTES {
        return None;
    }
    let kind = match format {
        image::ImageFormat::Png => Some(RasterKind::Png),
        image::ImageFormat::Jpeg => Some(RasterKind::Jpeg),
        image::ImageFormat::Gif => Some(RasterKind::Gif),
        image::ImageFormat::WebP => Some(RasterKind::Webp),
        _ => None,
    };
    match kind {
        Some(k) => Some((bytes, k, w as f32, h as f32)),
        None => {
            // Anything else (BMP, ICO) is decoded once and kept as PNG.
            Some((as_png(image::load_from_memory(&bytes).ok()?)?, RasterKind::Png, w as f32, h as f32))
        }
    }
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG in a folder of its own, removed afterwards.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("mdv-print-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255])).save(dir.join("a.png")).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn local(address: &str) -> ImageSource {
        ImageSource::Local(address.into())
    }

    #[test]
    fn one_file_is_held_once_however_its_address_is_spelt() {
        let dir = Folder::new("spelt");
        let doc = dir.0.join("doc.md");
        let store = RefCell::new(Store::default());
        let assets = PrintAssets { store: &store, document: Some(&doc), web_images: false };
        let first = assets.image(&local("a.png"));
        assert!(matches!(first, ImageState::Ready { width: 3.0, height: 2.0, .. }), "{first:?}");
        for same in ["a.png?1", "a.png?2", "a.png#x", "./a.png", "b/../a.png", "%61.png"] {
            assert_eq!(assets.image(&local(same)), first, "{same}");
        }
        assert_eq!(store.borrow().items.len(), 1);
        assert_eq!(store.borrow().raster_bytes as u64, std::fs::metadata(dir.0.join("a.png")).unwrap().len());
        assert_eq!(store.borrow().failed_images, 0);
    }

    #[test]
    fn images_past_the_limit_for_a_job_fail_and_are_counted() {
        let dir = Folder::new("limit");
        std::fs::copy(dir.0.join("a.png"), dir.0.join("b.png")).unwrap();
        let size = std::fs::metadata(dir.0.join("a.png")).unwrap().len() as usize;
        let doc = dir.0.join("doc.md");
        let store = RefCell::new(Store { raster_bytes: MAX_HELD_BYTES - size, ..Default::default() });
        let assets = PrintAssets { store: &store, document: Some(&doc), web_images: false };
        assert!(matches!(assets.image(&local("a.png")), ImageState::Ready { .. }), "exactly fits");
        assert_eq!(assets.image(&local("b.png")), ImageState::Failed);
        assert_eq!(assets.image(&local("b.png?again")), ImageState::Failed);
        assert_eq!(store.borrow().failed_images, 1);
        assert!(matches!(assets.image(&local("a.png?1")), ImageState::Ready { .. }), "what is held still prints");
        assert_eq!(store.borrow().raster_bytes, MAX_HELD_BYTES);
    }

    #[test]
    fn network_paths_never_reach_the_file_system() {
        let store = RefCell::new(Store::default());
        let assets = PrintAssets { store: &store, document: Some(Path::new("/docs/a.md")), web_images: false };
        for p in [r"\\attacker\share\a.png", "//attacker/share/a.png", "%5C%5Cattacker%5Cshare%5Ca.png"] {
            assert_eq!(assets.image(&local(p)), ImageState::Failed, "{p}");
        }
        assert_eq!(store.borrow().failed_images, 3);
    }
}
