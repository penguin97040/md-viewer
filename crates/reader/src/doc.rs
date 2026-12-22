//! A loaded document: chunking, outline, bounded parse cache and search. Port of
//! the v0.2 document code.
//!
//! Files up to 1 MB are parsed once and their chunks kept. Larger files, and files with lines too
//! long to lay out, are cut into sections of about 16 KB (see [`split`]), scanned once in parallel
//! for headings and link references (nothing else of that parse is kept), then each section is
//! parsed again when asked for, with a bounded cache.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::fold;
use crate::highlight::Budget;
use crate::model::*;
use crate::parse::{self, RefMap};
use crate::slug::Slugger;
use crate::split;

pub const TARGET_CHUNK_BYTES: usize = 16 * 1024;
pub const WHOLE_PARSE_LIMIT: usize = 1 << 20;
pub const CACHE_LIMIT: usize = 96;
/// Chunks can be much larger than the target when a file has no block boundaries to cut at.
const CACHE_TEXT_BYTES: usize = 4 << 20;
pub const MAX_FILE_BYTES: u64 = 256 << 20;

/// What the viewer needs to estimate a chunk's height before parsing it.
#[derive(Clone, Copy, Debug)]
pub struct ChunkMeta {
    pub start: u32,
    pub end: u32,
    pub lines: u32,
    pub first_heading: u32,
    pub heading_count: u32,
    /// Carries on from the chunk before, with no block boundary between them.
    pub joined: bool,
    prefix: split::Prefix,
}

impl ChunkMeta {
    pub fn bytes(&self) -> u32 {
        self.end - self.start
    }
}

enum Mode {
    Whole(Vec<Arc<ChunkContent>>),
    Sections(Mutex<Cache>),
}

#[derive(Default)]
struct Cache {
    map: HashMap<u32, (Arc<ChunkContent>, u64)>,
    clock: u64,
    /// Flat text held in `map`.
    bytes: usize,
    /// Parses done since the document opened; a test and the performance log read it.
    parses: u64,
}

pub struct Document {
    pub source: Arc<str>,
    pub path: Option<PathBuf>,
    pub chunks: Vec<ChunkMeta>,
    pub headings: Vec<HeadingInfo>,
    pub parse_time: Duration,
    /// One parse of one file: a reload gets a new id, so chunks can never mix versions.
    pub id: u64,
    refs: RefMap,
    mode: Mode,
    index: OnceLock<Vec<Box<str>>>,
    pub index_time: Mutex<Option<Duration>>,
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// An I/O error in plain words, as 0.2.6 showed them: the system's own message without Rust's
/// "(os error N)" tail, and in lower case on Unix, where Go's messages are.
pub fn plain_io_error(e: &std::io::Error) -> String {
    let full = e.to_string();
    let msg = match full.rfind(" (os error ") {
        Some(i) if full.ends_with(')') => &full[..i],
        _ => &full,
    };
    if cfg!(unix) {
        let mut c = msg.chars();
        return c.next().map_or_else(String::new, |f| f.to_lowercase().chain(c).collect());
    }
    msg.to_string()
}

impl Document {
    /// Reads and parses a file, refusing anything but a regular file of a sensible size.
    pub fn load(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| plain_io_error(&e))?;
        if !meta.is_file() {
            return Err("That is not a file".into());
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(format!("the file is larger than {} MB", MAX_FILE_BYTES >> 20));
        }
        let bytes = std::fs::read(path).map_err(|e| plain_io_error(&e))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(format!("the file is larger than {} MB", MAX_FILE_BYTES >> 20));
        }
        let mut d = Self::parse(bytes);
        d.path = Some(path.to_path_buf());
        Ok(d)
    }

    /// Parses markdown source. Invalid UTF-8 is replaced rather than refused.
    pub fn parse(bytes: Vec<u8>) -> Self {
        let t = Instant::now();
        let source: Arc<str> = normalise_newlines(bytes).into();
        let mut d = if source.len() <= WHOLE_PARSE_LIMIT && !split::has_long_lines(&source) { Self::parse_whole(source) } else { Self::parse_sections(source) };
        d.parse_time = t.elapsed();
        d
    }

    fn parse_whole(source: Arc<str>) -> Self {
        let w = parse::parse_whole(&source, TARGET_CHUNK_BYTES, false);
        let b = source.as_bytes();
        let mut chunks: Vec<ChunkMeta> = w
            .ranges
            .iter()
            .map(|&(s, e)| ChunkMeta { start: s, end: e, lines: count_lines(&b[s as usize..e as usize]), first_heading: 0, heading_count: 0, joined: false, prefix: split::Prefix::None })
            .collect();
        fill_heading_ranges(&mut chunks, &w.headings);
        let mut contents = w.chunks;
        contents.par_iter_mut().for_each(colour_chunk);
        Self {
            source,
            path: None,
            chunks,
            headings: w.headings,
            parse_time: Duration::ZERO,
            id: next_id(),
            refs: RefMap::default(),
            mode: Mode::Whole(contents.into_iter().map(Arc::new).collect()),
            index: OnceLock::new(),
            index_time: Mutex::new(None),
        }
    }

    fn parse_sections(source: Arc<str>) -> Self {
        let sections = split::sections(&source, TARGET_CHUNK_BYTES);
        let scans: Vec<parse::SectionScan> = sections.par_iter().map(|s| parse::scan_section(&with_prefix(&source, s.start, s.end, s.prefix))).collect();
        let b = source.as_bytes();
        let lines: Vec<u32> = sections.par_iter().map(|s| count_lines(&b[s.start..s.end])).collect();
        let mut slugs = Slugger::new();
        let mut headings = Vec::with_capacity(scans.iter().map(|s| s.headings.len()).sum());
        let mut chunks = Vec::with_capacity(sections.len());
        let mut refs = RefMap::default();
        for (ci, scan) in scans.into_iter().enumerate() {
            let first = headings.len() as u32;
            let n = scan.headings.len() as u32;
            for h in scan.headings {
                let id = match h.explicit_id.filter(|i| !i.is_empty()) {
                    Some(i) => {
                        slugs.reserve(&i);
                        i
                    }
                    None => slugs.slug(&h.text),
                };
                headings.push(HeadingInfo { level: h.level, text: h.text, id, chunk: ci as u32 });
            }
            for (label, dest, title) in scan.refs {
                refs.0.entry(label).or_insert((dest, title));
            }
            let sec = sections[ci];
            chunks.push(ChunkMeta { start: sec.start as u32, end: sec.end as u32, lines: lines[ci], first_heading: first, heading_count: n, joined: sec.joined, prefix: sec.prefix });
        }
        Self {
            source,
            path: None,
            chunks,
            headings,
            parse_time: Duration::ZERO,
            id: next_id(),
            refs,
            mode: Mode::Sections(Mutex::new(Cache::default())),
            index: OnceLock::new(),
            index_time: Mutex::new(None),
        }
    }

    pub fn is_whole(&self) -> bool {
        matches!(self.mode, Mode::Whole(_))
    }

    fn section_ids(&self, i: usize) -> Vec<String> {
        let m = &self.chunks[i];
        self.headings[m.first_heading as usize..(m.first_heading + m.heading_count) as usize].iter().map(|h| h.id.clone()).collect()
    }

    fn parse_chunk(&self, i: usize, colours: bool) -> ChunkContent {
        let m = &self.chunks[i];
        let src = with_prefix(&self.source, m.start as usize, m.end as usize, m.prefix);
        let base = m.start - (src.len() as u32 - m.bytes());
        let mut c = parse::parse_part(&src, base, i as u32, &self.refs, &self.section_ids(i), colours, matches!(m.prefix, split::Prefix::Table(..)));
        c.joined_before = m.joined;
        c.joined_after = self.chunks.get(i + 1).is_some_and(|n| n.joined);
        c
    }

    /// A parsed chunk, from the cache or parsed now. Safe from any thread.
    pub fn chunk(&self, i: usize) -> Arc<ChunkContent> {
        match &self.mode {
            Mode::Whole(c) => c[i].clone(),
            Mode::Sections(cache) => {
                if let Some(c) = self.cached(i) {
                    return c;
                }
                let content = Arc::new(self.parse_chunk(i, true));
                let mut g = crate::locked(cache);
                g.clock += 1;
                g.parses += 1;
                let clock = g.clock;
                g.bytes += content.text.len();
                if let Some(old) = g.map.insert(i as u32, (content.clone(), clock)) {
                    g.bytes -= old.0.text.len();
                }
                while g.map.len() > CACHE_LIMIT || (g.bytes > CACHE_TEXT_BYTES && g.map.len() > 8) {
                    let Some(old) = g.map.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| *k) else { break };
                    if let Some(gone) = g.map.remove(&old) {
                        g.bytes -= gone.0.text.len();
                    }
                }
                content
            }
        }
    }

    /// A parsed chunk only if it is ready without parsing.
    pub fn cached(&self, i: usize) -> Option<Arc<ChunkContent>> {
        match &self.mode {
            Mode::Whole(c) => Some(c[i].clone()),
            Mode::Sections(cache) => {
                let mut g = crate::locked(cache);
                g.clock += 1;
                let clock = g.clock;
                g.map.get_mut(&(i as u32)).map(|e| {
                    e.1 = clock;
                    e.0.clone()
                })
            }
        }
    }

    pub fn cached_count(&self) -> usize {
        match &self.mode {
            Mode::Whole(c) => c.len(),
            Mode::Sections(cache) => crate::locked(cache).map.len(),
        }
    }

    pub fn parse_count(&self) -> u64 {
        match &self.mode {
            Mode::Whole(_) => 0,
            Mode::Sections(cache) => crate::locked(cache).parses,
        }
    }

    fn text_index(&self) -> &Vec<Box<str>> {
        self.index.get_or_init(|| {
            let t = Instant::now();
            let v = (0..self.chunks.len())
                .into_par_iter()
                .map(|i| {
                    let folded = match &self.mode {
                        Mode::Whole(c) => fold::fold_skipping(&c[i].text, &c[i].no_find).0,
                        Mode::Sections(_) => {
                            // Colours are not needed for the text, and take most of a parse.
                            let c = self.parse_chunk(i, false);
                            fold::fold_skipping(&c.text, &c.no_find).0
                        }
                    };
                    folded.into_boxed_str()
                })
                .collect();
            *crate::locked(&self.index_time) = Some(t.elapsed());
            v
        })
    }

    /// The number of case-insensitive matches of `q` in each chunk, parsed or not.
    pub fn search(&self, q: &str) -> Vec<u32> {
        let q = fold::fold(q);
        if q.is_empty() {
            return vec![0; self.chunks.len()];
        }
        self.text_index().par_iter().map(|t| fold::count(t, &q)).collect()
    }

    /// Text between two document positions, in reading order, parsing chunks as needed. Does not
    /// mount anything, and keeps at most the cache limit of parsed chunks alive.
    pub fn text_between(&self, a: DocPos, b: DocPos) -> String {
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        let last = (b.chunk as usize).min(self.chunks.len().saturating_sub(1));
        // Chunks not in the cache are parsed in parallel, without colours, and not cached: a
        // selection over the whole file must not disturb the view or hold every chunk.
        let parts: Vec<String> = (a.chunk as usize..=last)
            .into_par_iter()
            .map(|ci| {
                let holder;
                let text: &str = match self.cached(ci) {
                    Some(c) => {
                        holder = c;
                        &holder.text
                    }
                    None => {
                        let parsed = self.parse_chunk(ci, false);
                        return slice_part(&parsed.text, ci as u32, a, b);
                    }
                };
                slice_part(text, ci as u32, a, b)
            })
            .collect();
        let total: usize = parts.iter().map(|p| p.len() + SEP_BLOCK.len()).sum();
        let mut out = String::with_capacity(total);
        for (ci, p) in (a.chunk as usize..).zip(&parts) {
            if p.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push_str(self.separator_before(ci));
            }
            out.push_str(p);
        }
        out
    }

    /// What joins chunk `ci`'s text to the text before it.
    fn separator_before(&self, ci: usize) -> &'static str {
        let m = &self.chunks[ci];
        if !m.joined {
            return SEP_BLOCK;
        }
        // A part keeps its own text; what parsing took away at the cut goes back. Code keeps its
        // own line ends, and a table's rows have none.
        match (m.prefix, self.source.as_bytes()[m.start as usize - 1]) {
            (split::Prefix::Table(..), _) => SEP_LINE,
            (split::Prefix::Fence(..), b'\n') => SEP_LINE,
            (split::Prefix::Fence(..), _) => "",
            (_, b'\n') => SEP_LINE,
            (_, b' ') => " ",
            _ => "",
        }
    }

    /// The whole text of the code block whose part in chunk `ci` has the text `span`: a block too
    /// long for one chunk has a part in each of several.
    pub fn code_text(&self, ci: usize, span: ByteSpan) -> String {
        let fence_part = |i: usize| self.chunks[i].joined && matches!(self.chunks[i].prefix, split::Prefix::Fence(..));
        let code_span = |b: Option<&Block>| match b {
            Some(Block::Code(c)) => Some(c.text),
            _ => None,
        };
        let c = self.chunk(ci);
        let at_start = fence_part(ci) && code_span(c.blocks.first()) == Some(span);
        let at_end = ci + 1 < self.chunks.len() && fence_part(ci + 1) && code_span(c.blocks.last()) == Some(span);
        if !at_start && !at_end {
            return c.slice(span).to_string();
        }
        let mut a = DocPos::new(ci as u32, span.start);
        let mut i = ci;
        if at_start {
            while fence_part(i) {
                i -= 1;
                let prev = self.chunk(i);
                a = DocPos::new(i as u32, code_span(prev.blocks.last()).map_or(0, |s| s.start));
                if code_span(prev.blocks.first()) != code_span(prev.blocks.last()) {
                    break;
                }
            }
        }
        let mut b = DocPos::new(ci as u32, span.end);
        let mut i = ci;
        if at_end {
            while i + 1 < self.chunks.len() && fence_part(i + 1) {
                i += 1;
                let next = self.chunk(i);
                b = DocPos::new(i as u32, code_span(next.blocks.first()).map_or(0, |s| s.end));
                if code_span(next.blocks.first()) != code_span(next.blocks.last()) {
                    break;
                }
            }
        }
        self.text_between(a, b)
    }

    /// The chunk holding an element id, looking at headings and at any parsed chunk.
    pub fn locate_id(&self, id: &str, prefer: usize) -> Option<(usize, u32)> {
        if prefer < self.chunks.len() {
            if let Some(c) = self.cached(prefer) {
                if let Some(a) = c.anchors.iter().find(|a| a.id == id) {
                    return Some((prefer, a.offset));
                }
            }
        }
        let lower = id.to_lowercase();
        let h = self.headings.iter().find(|h| h.id == id || h.id == lower)?;
        let i = h.chunk as usize;
        let c = self.chunk(i);
        c.anchors.iter().find(|a| a.id == h.id).map(|a| (i, a.offset))
    }
}

/// A section's text, with what must be parsed ahead of it.
fn with_prefix(source: &str, start: usize, end: usize, prefix: split::Prefix) -> std::borrow::Cow<'_, str> {
    match prefix {
        split::Prefix::None => source[start..end].into(),
        split::Prefix::Fence(a, b) | split::Prefix::Table(a, b) => {
            let (a, b) = (a as usize, b as usize);
            let mut s = String::with_capacity(b - a + end - start);
            s.push_str(&source[a..b]);
            s.push_str(&source[start..end]);
            s.into()
        }
    }
}

fn slice_part(text: &str, ci: u32, a: DocPos, b: DocPos) -> String {
    let from = if ci == a.chunk { (a.offset as usize).min(text.len()) } else { 0 };
    let to = if ci == b.chunk { (b.offset as usize).min(text.len()) } else { text.len() };
    if from >= to {
        return String::new();
    }
    text.get(from..to).unwrap_or("").to_string()
}

fn colour_chunk(c: &mut ChunkContent) {
    let text = std::mem::take(&mut c.text);
    colour_blocks(&mut c.blocks, &text, &mut Budget::default());
    c.text = text;
}

fn colour_blocks(blocks: &mut [Block], text: &str, budget: &mut Budget) {
    for b in blocks {
        match b {
            Block::Code(cb) if cb.copyable => {
                if let Some(lang) = cb.lang.as_deref() {
                    cb.tokens = crate::highlight::highlight(lang, &text[cb.text.range()], cb.text.start, budget);
                }
            }
            Block::Quote { blocks, .. } | Block::Aligned { blocks, .. } => colour_blocks(blocks, text, budget),
            Block::Details(d) => colour_blocks(&mut d.blocks, text, budget),
            Block::List(l) => l.items.iter_mut().for_each(|i| colour_blocks(&mut i.blocks, text, budget)),
            Block::DefinitionList { items, .. } => items.iter_mut().flat_map(|i| i.definitions.iter_mut()).for_each(|d| colour_blocks(d, text, budget)),
            Block::Footnotes { items, .. } => items.iter_mut().for_each(|i| colour_blocks(&mut i.blocks, text, budget)),
            _ => {}
        }
    }
}

fn fill_heading_ranges(chunks: &mut [ChunkMeta], headings: &[HeadingInfo]) {
    let mut first = vec![None; chunks.len()];
    for (i, h) in headings.iter().enumerate() {
        let c = h.chunk as usize;
        if c < chunks.len() {
            first[c].get_or_insert(i as u32);
            chunks[c].heading_count += 1;
        }
    }
    let mut next = headings.len() as u32;
    for i in (0..chunks.len()).rev() {
        chunks[i].first_heading = first[i].unwrap_or(next);
        next = chunks[i].first_heading;
    }
}

fn count_lines(b: &[u8]) -> u32 {
    memchr::memchr_iter(b'\n', b).count() as u32 + 1
}

fn normalise_newlines(bytes: Vec<u8>) -> String {
    let s = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    if !s.contains('\r') {
        return s;
    }
    s.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    #[test]
    fn io_errors_are_plain() {
        let Err(e) = Document::load(std::path::Path::new("/definitely/not/here.md")) else { panic!("loaded") };
        assert!(!e.contains("os error"), "{e}");
        #[cfg(unix)]
        assert_eq!(e, "no such file or directory");
    }

    use super::*;
    use std::fmt::Write;

    #[test]
    fn one_long_line_reads_back_whole() {
        let src = "plain word ".repeat(1 << 18);
        let d = Document::parse(src.clone().into_bytes());
        assert!(d.chunks.len() > 10);
        assert!(d.chunks[1..].iter().all(|m| m.joined));
        let end = DocPos::new(d.chunks.len() as u32 - 1, u32::MAX);
        assert_eq!(d.text_between(DocPos::new(0, 0), end), src.trim_end());
        let (first, last) = (d.chunk(0), d.chunk(d.chunks.len() - 1));
        assert!(!first.joined_before && first.joined_after && last.joined_before && !last.joined_after);
        assert_eq!(d.search("plain").iter().sum::<u32>(), 1 << 18);
    }

    #[test]
    fn a_short_line_paragraph_reads_back_whole() {
        let src = "word\n".repeat(1 << 18);
        let d = Document::parse(src.clone().into_bytes());
        assert!(d.chunks.len() > 5);
        let end = DocPos::new(d.chunks.len() as u32 - 1, u32::MAX);
        assert_eq!(d.text_between(DocPos::new(0, 0), end).split_whitespace().count(), 1 << 18);
    }

    #[test]
    fn a_long_code_block_stays_code_and_copies_whole() {
        let code = "# not a heading\n".repeat(1 << 17);
        let src = format!("Before.\n\n```python\n{code}```\n\nAfter.\n");
        let d = Document::parse(src.into_bytes());
        assert!(d.chunks.len() > 3);
        assert!(d.headings.is_empty(), "{}", d.headings.len());
        for i in 1..d.chunks.len() - 1 {
            let c = d.chunk(i);
            let Some(Block::Code(b)) = c.blocks.first() else { panic!("{i}: {:?}", c.blocks.first()) };
            assert_eq!(b.lang.as_deref(), Some("python"));
        }
        let mid = d.chunks.len() / 2;
        let Block::Code(b) = &d.chunk(mid).blocks[0] else { panic!() };
        assert_eq!(d.code_text(mid, b.text), code.trim_end());
        let last = d.chunk(d.chunks.len() - 1);
        assert!(matches!(last.blocks.last(), Some(Block::Paragraph { .. })));
    }

    #[test]
    fn a_long_table_keeps_its_columns_and_one_header() {
        let rows = 1usize << 17;
        let src = format!("Intro.\n\n| first | second |\n|---|:--|\n{}\nAfter.\n", "| 1 | 2 |\n".repeat(rows));
        let d = Document::parse(src.into_bytes());
        assert!(d.chunks.len() > 1);
        let mut total = 0;
        for i in 0..d.chunks.len() {
            let c = d.chunk(i);
            for b in &c.blocks {
                if let Block::Table(t) = b {
                    assert_eq!(!t.head.is_empty(), i == 0, "chunk {i}");
                    assert_eq!(t.aligns.len(), 2);
                    assert!(t.rows.iter().all(|r| r.cells.len() == 2));
                    total += t.rows.len();
                }
            }
        }
        assert_eq!(total, rows);
        assert_eq!(d.search("first").iter().sum::<u32>(), 1);
        let end = DocPos::new(d.chunks.len() as u32 - 1, u32::MAX);
        let text = d.text_between(DocPos::new(0, 0), end);
        assert_eq!(text.matches('\t').count(), rows + 1);
        assert_eq!(text.lines().filter(|l| *l == "1\t2").count(), rows);
    }

    #[test]
    fn a_small_table_in_a_large_file_is_not_touched() {
        let mut src = String::from("| a | b |\n|---|---|\n| 1 | 2 |\n\n");
        src.push_str(&"Paragraph.\n\n".repeat(1 << 18));
        let d = Document::parse(src.into_bytes());
        assert!(d.chunks.iter().all(|m| !m.joined));
        assert!(matches!(&d.chunk(0).blocks[0], Block::Table(t) if t.head.len() == 1));
    }

    fn big_doc(n: usize) -> Vec<u8> {
        let mut b = String::new();
        let mut i = 0;
        while b.len() < n {
            write!(
                b,
                "## Heading {i}\n\nA paragraph with **bold**, *italic*, `code` and a [link](https://example.com/{i}). Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore.\n\n- item one\n- item two\n  - nested\n\n| col a | col b | col c |\n|---|---|---|\n| {i} | two | three |\n| x | y | z |\n\n```js\nfunction f{i}(a, b) {{ return a + b; }}\n```\n\n> A quote line.\n\n"
            )
            .unwrap();
            i += 1;
        }
        b.into_bytes()
    }

    /// `TestSearch`.
    #[test]
    fn search_counts() {
        let d = Document::parse(b"# Apple\n\nAn apple a day.\n\n```\napple pie\n```\n\n| APPLE | x |\n|---|---|\n".to_vec());
        assert_eq!(d.search("apple")[0], 4);
        assert_eq!(d.search("  ")[0], 0);
    }

    /// `TestSectionMode`.
    #[test]
    fn section_mode() {
        let mut b = String::from("See [the ref][r] and [jump](#heading-1).\n\n");
        let mut i = 0;
        while b.len() < WHOLE_PARSE_LIMIT + 100_000 {
            write!(b, "## Heading\n\nText {i} with some words to fill the section up nicely.\n\n").unwrap();
            i += 1;
        }
        b.push_str("[r]: https://example.com/ref\n");
        let d = Document::parse(b.into_bytes());
        assert!(!d.is_whole() && d.chunks.len() >= 10, "{}", d.chunks.len());
        let c0 = d.chunk(0);
        let Block::Paragraph { content, .. } = &c0.blocks[0] else { panic!() };
        assert!(
            content.iter().any(|i| matches!(i, Inline::Link { target: LinkTarget::Web(u), .. } if u == "https://example.com/ref")),
            "cross-section reference not resolved: {content:?}"
        );
        assert_eq!(d.headings[1].id, "heading-1");
        let last = d.headings.last().unwrap();
        let c = d.chunk(last.chunk as usize);
        assert!(c.anchors.iter().any(|a| a.id == last.id), "id {} not in chunk {}", last.id, last.chunk);
        assert_eq!(d.search("text 5 with")[0], 1);
    }

    #[test]
    fn section_cache_is_bounded() {
        let d = Document::parse(big_doc(4 << 20));
        assert!(d.chunks.len() > CACHE_LIMIT * 2, "{}", d.chunks.len());
        for i in 0..d.chunks.len() {
            let _ = d.chunk(i);
        }
        assert!(d.cached_count() <= CACHE_LIMIT, "{}", d.cached_count());
        assert_eq!(d.parse_count() as usize, d.chunks.len());
    }

    #[test]
    fn opening_a_large_file_keeps_no_blocks() {
        let d = Document::parse(big_doc(2 << 20));
        assert_eq!(d.cached_count(), 0);
        assert_eq!(d.parse_count(), 0);
        let total: u32 = d.chunks.iter().map(ChunkMeta::bytes).sum();
        assert_eq!(total as usize, d.source.len());
    }

    #[test]
    fn selection_text_crosses_unparsed_chunks() {
        let d = Document::parse(big_doc(2 << 20));
        // Chunks 5..=7, with the middle one never asked for before.
        let (a, b) = (d.chunk(5), d.chunk(7));
        assert!(d.cached(6).is_none());
        let start = a.text.len() as u32 - 10;
        let t = d.text_between(DocPos::new(5, start), DocPos::new(7, 20));
        assert!(t.starts_with(&a.text[start as usize..]));
        assert!(t.ends_with(&b.text[..20]));
        assert!(t.contains(&d.chunk(6).text));
        // The same with the positions the other way round.
        assert_eq!(t, d.text_between(DocPos::new(7, 20), DocPos::new(5, start)));
    }

    #[test]
    fn crlf_and_invalid_utf8() {
        let d = Document::parse(b"# A\r\n\r\nB\rC \xff D\n".to_vec());
        assert_eq!(d.source.as_ref(), "# A\n\nB\nC \u{fffd} D\n");
    }

    #[test]
    fn refuses_folders() {
        assert!(Document::load(Path::new("/")).is_err());
        assert!(Document::load(Path::new("/dev/null")).is_err());
    }

    #[test]
    fn chunk_meta_heading_ranges() {
        let d = Document::parse(big_doc(2 << 20));
        for (ci, m) in d.chunks.iter().enumerate() {
            for h in &d.headings[m.first_heading as usize..(m.first_heading + m.heading_count) as usize] {
                assert_eq!(h.chunk as usize, ci);
            }
        }
        let n: u32 = d.chunks.iter().map(|m| m.heading_count).sum();
        assert_eq!(n as usize, d.headings.len());
    }

    /// Run with `MDV_BIG=<big25.md> cargo test --release -p mdv-reader big_file -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn big_file_timing() {
        let path = std::env::var("MDV_BIG").expect("MDV_BIG");
        let t = Instant::now();
        let d = Document::load(Path::new(&path)).unwrap();
        eprintln!("load+parse {:?} (parse {:?}), chunks {}, headings {}", t.elapsed(), d.parse_time, d.chunks.len(), d.headings.len());
        let t = Instant::now();
        let n: u32 = d.search("colour number").iter().sum();
        eprintln!("first search {:?}: {n} matches (index {:?})", t.elapsed(), d.index_time.lock().unwrap());
        let t = Instant::now();
        let n: u32 = d.search("lorem ipsum").iter().sum();
        eprintln!("second search {:?}: {n} matches", t.elapsed());
        let t = Instant::now();
        let _ = d.chunk(d.chunks.len() / 2);
        eprintln!("one chunk with colours {:?}", t.elapsed());
    }
}
