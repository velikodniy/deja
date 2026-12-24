//! The one open document, plus the render path that turns a page into PNG bytes.
//!
//! Two memory facts drive the shape of this module:
//!
//! * A `DjVuPage` memoises its decoded layers (background pixmap, mask,
//!   foreground) for as long as the document lives — the crate measures this at
//!   roughly 11 MB per rendered page. Left alone, reading a 1000-page book would
//!   retain gigabytes, so every render is followed by an LRU sweep back down to
//!   [`RENDER_CACHE_BUDGET`]. That is also why this module drives `DjVuDocument`
//!   directly instead of the high-level `djvu_rs::Document` wrapper, which does
//!   not expose the eviction hook.
//! * Nothing is ever rendered above a page's own pixel dimensions. Past native
//!   resolution there is no further detail to recover, so deep zoom costs the
//!   viewer no extra memory — the image is simply scaled up for display.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use djvu_rs::djvu_document::DjVuDocument;
use djvu_rs::djvu_render::{render_pixmap, RenderOptions};
use djvu_rs::iff::{self, Chunk};
use djvu_rs::{bzz, bzz_encode, Pixmap, Rotation};
use serde::Serialize;

/// Ceiling for retained per-page decode caches. At the crate's measured ~11 MB
/// per page this keeps roughly twenty pages warm, so paging back and forth
/// around the current position is instant while memory stays flat.
const RENDER_CACHE_BUDGET: usize = 256 * 1024 * 1024;

/// Absolute safety net on a single render, in device pixels. The frontend
/// already caps requests at the page's native size; this only catches pages
/// whose native size is itself extreme.
const MAX_RENDER_PIXELS: u64 = 30_000_000;
const MAX_RENDER_DIMENSION: u32 = 12_000;

/// What the UI needs to describe a freshly opened file.
///
/// Every page's size ships with the open, so the viewer can lay out the whole
/// scroll height immediately instead of chasing metadata page by page. The
/// decoder parses page headers eagerly, so this is a field read per page.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DocumentInfo {
    /// Monotonic identifier for this open document, used to drop stale renders.
    pub id: u64,
    pub name: String,
    pub pages: Vec<PageSize>,
}

/// A page's native size, already corrected for the page's own rotation.
#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub struct PageSize {
    pub width: u32,
    pub height: u32,
    /// Scan resolution, used to turn "100% zoom" into physical size.
    pub dpi: u16,
}

struct OpenDocument {
    id: u64,
    doc: DjVuDocument,
}

/// The viewer's shared state: at most one document, open at a time.
#[derive(Clone)]
pub struct Library {
    open: Arc<Mutex<Option<OpenDocument>>>,
    next_id: Arc<AtomicU64>,
    /// Ceiling for retained decode caches; only tests vary it.
    budget: usize,
}

impl Default for Library {
    fn default() -> Self {
        Library::with_budget(RENDER_CACHE_BUDGET)
    }
}

impl Library {
    fn with_budget(budget: usize) -> Self {
        Library {
            open: Arc::new(Mutex::new(None)),
            next_id: Arc::new(AtomicU64::new(1)),
            budget,
        }
    }

    /// Parse `path` and make it the current document.
    pub fn open(&self, path: &Path) -> Result<DocumentInfo, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("Could not read this file: {e}"))?;
        let normalized = normalize_legacy_dirm_ids(&bytes);
        let source = normalized.as_deref().unwrap_or(&bytes);

        // `parse_from_dir` handles single-page, bundled, and indirect documents
        // in one pass, resolving indirect sibling files relative to `path`.
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let doc = DjVuDocument::parse_from_dir(source, dir)
            .map_err(|e| format!("Could not open this document: {e}"))?;

        // The pages own their chunk bytes now, so the file buffers can go.
        drop(normalized);
        drop(bytes);

        let page_count = doc.page_count();
        if page_count == 0 {
            return Err("This document has no pages.".into());
        }

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        let pages = (0..page_count)
            .map(|index| measure(&doc, index))
            .collect::<Result<Vec<_>, _>>()?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        // Replacing the document wholesale recovers from an earlier decode panic.
        let mut guard = self.open.lock().unwrap_or_else(|e| {
            self.open.clear_poison();
            e.into_inner()
        });
        *guard = Some(OpenDocument { id, doc });

        Ok(DocumentInfo { id, name, pages })
    }

    /// Render one page at `width × height` device pixels and encode it as PNG.
    /// Returns `Ok(None)` without decoding when `doc_id` refers to a superseded document.
    pub fn render(
        &self,
        doc_id: u64,
        index: usize,
        width: u32,
        height: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let Some(pixmap) = self.decode(doc_id, index, width, height)? else {
            return Ok(None);
        };
        encode_png(&pixmap).map(Some)
    }

    fn decode(
        &self,
        doc_id: u64,
        index: usize,
        width: u32,
        height: u32,
    ) -> Result<Option<Pixmap>, String> {
        let (width, height) = clamp_render_size(width, height);

        let mut guard = self.lock()?;
        let open = guard.as_mut().ok_or("No document is open.")?;
        if open.id != doc_id {
            return Ok(None);
        }

        let page = open
            .doc
            .page(index)
            .map_err(|e| format!("Page {} could not be read: {e}", index + 1))?;

        // The decoder applies page rotation after rendering. Requests arrive
        // in display space, so quarter turns need pre-rotation dimensions.
        let (width, height) = orient(page.rotation(), width, height);
        let opts = RenderOptions {
            width,
            height,
            ..Default::default()
        };
        let pixmap = render_pixmap(page, &opts)
            .map_err(|e| format!("Page {} could not be rendered: {e}", index + 1))?;

        // Drop the least-recently-rendered pages' decode caches. The page just
        // rendered is the most recent, so it survives; naming it explicitly
        // makes that a guarantee rather than a consequence of the LRU order.
        open.doc.enforce_cache_budget(self.budget, &[index]);

        Ok(Some(pixmap))
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<OpenDocument>>, String> {
        self.open
            .lock()
            .map_err(|_| "The document state was left inconsistent by an earlier error.".into())
    }
}

/// Swap dimensions for quarter-turn rotations (self-inverse).
fn orient(rotation: Rotation, width: u32, height: u32) -> (u32, u32) {
    match rotation {
        Rotation::Cw90 | Rotation::Ccw90 => (height, width),
        _ => (width, height),
    }
}

/// A page's size in display space, i.e. after its own declared rotation.
fn measure(doc: &DjVuDocument, index: usize) -> Result<PageSize, String> {
    let page = doc
        .page(index)
        .map_err(|e| format!("Page {} could not be read: {e}", index + 1))?;

    let (width, height) = orient(page.rotation(), page.width() as u32, page.height() as u32);
    Ok(PageSize {
        width: width.max(1),
        height: height.max(1),
        dpi: page.dpi().max(1),
    })
}

/// Shrink a requested render to the pixel budget, preserving aspect ratio.
fn clamp_render_size(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (width.max(1), height.max(1));
    let by_area = (MAX_RENDER_PIXELS as f64 / (w as f64 * h as f64)).sqrt();
    let by_side = MAX_RENDER_DIMENSION as f64 / w.max(h) as f64;
    let factor = by_area.min(by_side);

    if factor >= 1.0 {
        return (w, h);
    }
    (
        ((w as f64 * factor) as u32).max(1),
        ((h as f64 * factor) as u32).max(1),
    )
}

/// Encode an opaque RGBA pixmap as PNG.
///
/// Scans are overwhelmingly neutral, so drop to a single 8-bit grey channel
/// when no pixel carries colour — a quarter of the bytes to compress and to
/// push across the IPC boundary. Rows are converted and written one at a time
/// so a full second copy of a large page never exists. Alpha is always dropped:
/// rendered DjVu pages are opaque.
fn encode_png(pixmap: &Pixmap) -> Result<Vec<u8>, String> {
    let (width, height) = (pixmap.width, pixmap.height);
    let rgba = pixmap.data.as_slice();
    let grey = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|px| px[0] == px[1] && px[1] == px[2]);
    let channels = if grey { 1 } else { 3 };

    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(if grey {
        png::ColorType::Grayscale
    } else {
        png::ColorType::Rgb
    });
    encoder.set_depth(png::BitDepth::Eight);
    // Scans are large; favour encode speed over the last few percent of size.
    encoder.set_compression(png::Compression::Fast);

    let mut writer = encoder.write_header().map_err(png_err)?;
    {
        let mut stream = writer.stream_writer().map_err(png_err)?;
        let row_pixels = width as usize;
        let mut row = vec![0u8; row_pixels * channels];

        for src in rgba.chunks_exact(row_pixels * 4) {
            if grey {
                for (dst, px) in row.iter_mut().zip(src.as_chunks::<4>().0) {
                    *dst = px[0];
                }
            } else {
                for (dst, px) in row.as_chunks_mut::<3>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    dst.copy_from_slice(&px[..3]);
                }
            }
            stream.write_all(&row).map_err(png_err)?;
        }
        stream.finish().map_err(png_err)?;
    }
    writer.finish().map_err(png_err)?;

    Ok(out)
}

fn png_err(e: impl fmt::Display) -> String {
    format!("Could not encode the page: {e}")
}

/// Older bundled DjVu scans sometimes store non-UTF-8 component IDs (e.g.
/// legacy Cyrillic bytes) in `DIRM` and `INCL` chunks, which `djvu-rs` drops
/// or collides under UTF-8 decoding. Rewrite those IDs to collision-free ASCII
/// before parsing; normal UTF-8 documents return `None` without copying.
fn normalize_legacy_dirm_ids(bytes: &[u8]) -> Option<Vec<u8>> {
    let dirm = find_bundled_dirm(bytes)?;
    let count = u16::from_be_bytes([dirm[1], dirm[2]]) as usize;
    let meta_start = 3 + count * 4;
    let meta = bzz::bzz_decode(dirm.get(meta_start..)?).ok()?;
    if !has_non_utf8_dirm_strings(&meta, count)? {
        return None;
    }

    let mut file = iff::parse(bytes).ok()?;
    let Chunk::Form { children, .. } = &mut file.root else {
        return None;
    };

    let replacements = rewrite_dirm_chunk(children, count, meta_start, &meta)?;
    for chunk in children.iter_mut() {
        let Chunk::Form { children, .. } = chunk else {
            continue;
        };
        for child in children {
            if let Chunk::Leaf { id, data } = child {
                if id == b"INCL" {
                    if let Some(replacement) = replacements.get(data.trim_ascii_end()) {
                        *data = replacement.clone();
                    }
                }
            }
        }
    }

    let mut out = iff::emit(&file);
    patch_bundled_dirm_offsets(&mut out, count);
    Some(out)
}

fn find_bundled_dirm(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.len() < 16 || &bytes[..8] != b"AT&TFORM" || &bytes[12..16] != b"DJVM" {
        return None;
    }
    let mut pos = 16usize;
    while pos.checked_add(8)? <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let payload_end = pos.checked_add(8)?.checked_add(len)?;
        let payload = bytes.get(pos + 8..payload_end)?;
        if id == b"DIRM" {
            return (payload.len() >= 3 && payload[0] & 0x80 != 0).then_some(payload);
        }
        pos = payload_end.checked_add(len & 1)?;
    }
    None
}

fn read_cstr<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let rest = data.get(*pos..)?;
    let nul = rest.iter().position(|&b| b == 0)?;
    *pos += nul + 1;
    Some(&rest[..nul])
}

struct DirmEntry<'a> {
    id: &'a [u8],
    // Optional name and title in file order. An empty field still has a terminator.
    labels: [Option<&'a [u8]>; 2],
}

fn read_dirm_entry<'a>(meta: &'a [u8], pos: &mut usize, flag: u8) -> Option<DirmEntry<'a>> {
    let id = read_cstr(meta, pos)?;
    let mut labels = [None; 2];
    for (field, mask) in labels.iter_mut().zip([0x80, 0x40]) {
        if flag & mask != 0 {
            *field = Some(read_cstr(meta, pos)?);
        }
    }
    Some(DirmEntry { id, labels })
}

fn has_non_utf8_dirm_strings(meta: &[u8], count: usize) -> Option<bool> {
    let flags = meta.get(count * 3..count * 4)?;
    let mut pos = count * 4;
    for &flag in flags {
        let entry = read_dirm_entry(meta, &mut pos, flag)?;
        if std::iter::once(entry.id)
            .chain(entry.labels.into_iter().flatten())
            .any(|raw| std::str::from_utf8(raw).is_err())
        {
            return Some(true);
        }
    }
    Some(false)
}

fn rewrite_dirm_chunk(
    children: &mut [Chunk],
    count: usize,
    meta_start: usize,
    meta: &[u8],
) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
    let flags = meta.get(count * 3..count * 4)?;

    // Collect existing UTF-8 IDs so generated ASCII IDs cannot collide with them.
    let mut existing = HashSet::new();
    let mut scan = count * 4;
    for &flag in flags {
        let entry = read_dirm_entry(meta, &mut scan, flag)?;
        if std::str::from_utf8(entry.id).is_ok() {
            existing.insert(entry.id.to_vec());
        }
    }

    let mut new_meta = Vec::with_capacity(meta.len());
    new_meta.extend_from_slice(meta.get(..count * 4)?);
    let mut replacements = BTreeMap::new();
    let mut pos = count * 4;

    for &flag in flags {
        let DirmEntry { id: raw_id, labels } = read_dirm_entry(meta, &mut pos, flag)?;
        if std::str::from_utf8(raw_id).is_ok() {
            new_meta.extend_from_slice(raw_id);
        } else {
            let ascii = replacements
                .entry(raw_id.to_vec())
                .or_insert_with(|| unique_ascii_id(raw_id, &mut existing));
            new_meta.extend_from_slice(ascii);
        }
        new_meta.push(0);

        for raw in labels.into_iter().flatten() {
            new_meta.extend_from_slice(String::from_utf8_lossy(raw).as_bytes());
            new_meta.push(0);
        }
    }

    let dirm_data = children.iter_mut().find_map(|chunk| match chunk {
        Chunk::Leaf { id, data } if id == b"DIRM" => Some(data),
        _ => None,
    })?;
    dirm_data.truncate(meta_start);
    dirm_data.extend(bzz_encode::bzz_encode(&new_meta));
    Some(replacements)
}

fn unique_ascii_id(raw: &[u8], existing: &mut HashSet<Vec<u8>>) -> Vec<u8> {
    let mut base = String::from("__deja_");
    for &byte in raw {
        let _ = fmt::write(&mut base, format_args!("{byte:02x}"));
    }
    let mut candidate = base.clone().into_bytes();
    let mut suffix = 1usize;
    while !existing.insert(candidate.clone()) {
        candidate = format!("{base}_{suffix}").into_bytes();
        suffix += 1;
    }
    candidate
}

fn patch_bundled_dirm_offsets(out: &mut [u8], count: usize) {
    let mut dirm_table = None;
    let mut form_offsets = Vec::with_capacity(count);
    let mut pos = 16usize;

    while pos + 8 <= out.len() {
        let id = &out[pos..pos + 4];
        let len = u32::from_be_bytes([out[pos + 4], out[pos + 5], out[pos + 6], out[pos + 7]]) as usize;
        if id == b"DIRM" {
            dirm_table = Some(pos + 8 + 3);
        } else if id == b"FORM" {
            form_offsets.push(pos as u32);
        }
        let Some(next) = pos
            .checked_add(8)
            .and_then(|p| p.checked_add(len))
            .and_then(|p| p.checked_add(len & 1))
        else {
            return;
        };
        pos = next;
    }

    if let Some(table) = dirm_table {
        if form_offsets.len() == count && table + count * 4 <= out.len() {
            for (i, offset) in form_offsets.into_iter().enumerate() {
                out[table + i * 4..table + (i + 1) * 4].copy_from_slice(&offset.to_be_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use djvu_rs::djvu_encode::{encode_djvm_layered_shared, EncodeQuality};

    const DPI: u16 = 200;
    const PAGE_W: u32 = 420;
    const PAGE_H: u32 = 560;

    /// Unique temp file that cleans itself up even if an assertion panics.
    struct TempFile(PathBuf);

    impl TempFile {
        fn write(bytes: &[u8]) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("deja-test-{}-{n}.djvu", std::process::id()));
                match std::fs::File::create_new(&path) {
                    Ok(mut file) => {
                        let temp = TempFile(path);
                        file.write_all(bytes).expect("write temp djvu");
                        return temp;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp djvu: {e}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn missing_indirect_page_reports_the_component_name() {
        // One external page: zero size, page flag, then the NUL-terminated ID.
        let name = format!("deja-missing-{}.djvu", std::process::id());
        let metadata = format!("\0\0\0\x01{name}\0");
        let mut data = vec![0, 0, 1];
        data.extend(bzz_encode::bzz_encode(metadata.as_bytes()));
        let dirm = Chunk::Leaf { id: *b"DIRM", data };
        let bytes = iff::partial_emit(*b"DJVM", &[iff::EmitPart::Chunk(&dirm)]).expect("index");
        let file = TempFile::write(&bytes);
        let Err(error) = Library::default().open(file.path()) else {
            panic!("opened an index with a missing page");
        };
        assert!(error.contains(&name), "{error}");
    }

    /// Write a small multi-page document to a temp file and open it.
    fn sample(pages: usize) -> (Library, DocumentInfo, TempFile) {
        sample_with_budget(pages, RENDER_CACHE_BUDGET)
    }

    fn sample_with_budget(pages: usize, budget: usize) -> (Library, DocumentInfo, TempFile) {
        let pixmaps: Vec<Pixmap> = (0..pages)
            .map(|n| {
                let mut pm = Pixmap::white(PAGE_W, PAGE_H);
                // A band whose height identifies the page, so renders differ.
                for y in 40..(60 + n as u32 * 20) {
                    for x in 40..PAGE_W - 40 {
                        pm.set_rgb(x, y, 0x20, 0x20, 0x20);
                    }
                }
                pm
            })
            .collect();

        let bytes = encode_djvm_layered_shared(&pixmaps, EncodeQuality::Quality, DPI, None, 2)
            .expect("encode");
        let file = TempFile::write(&bytes);

        let library = Library::with_budget(budget);
        let info = library.open(file.path()).expect("open");
        (library, info, file)
    }

    #[test]
    fn opens_reports_page_sizes_and_renders_png() {
        let (library, info, _file) = sample(4);
        assert_eq!(info.pages.len(), 4);
        for size in &info.pages {
            assert_eq!((size.width, size.height), (PAGE_W, PAGE_H));
            assert_eq!(size.dpi, DPI);
        }

        let png = library
            .render(info.id, 1, PAGE_W, PAGE_H)
            .expect("render")
            .expect("current document must render");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "expected a PNG signature");
        assert!(png.len() > 100);
        assert!(
            library.render(info.id + 1, 0, PAGE_W, PAGE_H).expect("stale check").is_none(),
            "stale document ID must skip decoding"
        );
        assert!(
            library.render(info.id, 9, 100, 100).is_err(),
            "page past the end must fail"
        );
    }

    // Exercise the directory in isolation, without encoding page images. The
    // offset table is unused because this fixture has no component forms.
    fn normalize_directory(flags: &[u8], strings: &[u8]) -> Option<Vec<u8>> {
        let count = flags.len();
        let mut meta = vec![0; count * 3];
        meta.extend_from_slice(flags);
        meta.extend_from_slice(strings);

        let mut data = vec![0x81];
        data.extend_from_slice(&(count as u16).to_be_bytes());
        let meta_start = 3 + count * 4;
        data.resize(meta_start, 0);
        data.extend(bzz_encode::bzz_encode(&meta));
        let dirm = Chunk::Leaf { id: *b"DIRM", data };
        let bytes = iff::partial_emit(*b"DJVM", &[iff::EmitPart::Chunk(&dirm)]).expect("index");
        let normalized = normalize_legacy_dirm_ids(&bytes)?;
        let directory = find_bundled_dirm(&normalized).expect("rewritten directory");
        let mut result = bzz::bzz_decode(&directory[meta_start..]).expect("rewritten metadata");
        assert_eq!(&result[..count * 4], &meta[..count * 4]);
        result.drain(..count * 4);
        Some(result)
    }

    #[test]
    fn legacy_id_avoids_a_later_valid_id() {
        let strings = normalize_directory(
            &[0xc0, 0x81, 0x41, 0x01],
            b"\x80\0name\0title\0__deja_80\0\0p2\0second\0p3\0",
        )
        .expect("legacy ID needs replacement");
        let mut fields = strings.splitn(2, |&byte| byte == 0);
        let id = fields.next().unwrap();
        assert!(!id.is_empty() && id.is_ascii());
        assert_ne!(id, b"__deja_80");
        assert_eq!(
            fields.next().unwrap(),
            b"name\0title\0__deja_80\0\0p2\0second\0p3\0"
        );
    }

    #[test]
    fn only_invalid_labels_need_conversion_when_ids_are_utf8() {
        for flag in [0x81, 0x41] {
            let flags = [flag, 0xc1];
            let valid = "a\0café\0b\0\0title\0".as_bytes();
            assert!(normalize_directory(&flags, valid).is_none());
            let rewritten = normalize_directory(&flags, b"a\0bad\xff\0b\0\0title\0")
                .expect("legacy label needs conversion");
            assert_eq!(rewritten, "a\0bad\u{fffd}\0b\0\0title\0".as_bytes());
        }
    }

    #[test]
    fn truncated_directory_does_not_apply_partial_replacements() {
        // The first ID triggers normalization before the incomplete second entry.
        for (flag, strings) in [
            (0x01, &b"\x80\0id"[..]),
            (0x81, b"\x80\0id\0name"),
            (0x41, b"\x80\0id\0"),
            (0xc1, b"\x80\0id\0name\0title"),
        ] {
            assert!(normalize_directory(&[0, flag], strings).is_none());
        }
    }

    #[test]
    fn legacy_dictionary_ids_render_without_collisions() {
        let original_bytes = build_two_dict_bundle();
        let file = TempFile::write(&original_bytes);

        let library = Library::default();
        let info = library.open(file.path()).expect("open original");
        let expected: Vec<_> = (0..info.pages.len())
            .map(|index| {
                library
                    .render(info.id, index, PAGE_W, PAGE_H)
                    .expect("original page")
                    .expect("current doc")
            })
            .collect();

        let legacy_bytes = rewrite_bundle_ids_to_colliding_legacy(&original_bytes);
        std::fs::write(file.path(), &legacy_bytes).expect("write legacy document");

        let info = library.open(file.path()).expect("open legacy document");
        assert_eq!(info.pages.len(), expected.len());
        for (index, expected_png) in expected.iter().enumerate() {
            assert_eq!(
                &library
                    .render(info.id, index, PAGE_W, PAGE_H)
                    .expect("legacy page")
                    .expect("current doc"),
                expected_png,
                "legacy dictionary lookup changed page {index}"
            );
        }
    }

    /// Build a bundled DJVM with two distinct shared symbol dictionaries so a
    /// colliding dictionary lookup visibly corrupts one pair of pages.
    fn build_two_dict_bundle() -> Vec<u8> {
        let mut writer = djvu_rs::djvm::DjvmStreamWriter::new(
            Vec::new(),
            djvu_rs::djvm::DjvmSpool::Memory,
        )
        .expect("bundle writer");

        for (bundle_index, symbol_width) in [5, 9].into_iter().enumerate() {
            let bundle = symbol_bundle(symbol_width);
            let file = iff::parse(&bundle).expect("parse symbol bundle");
            let Chunk::Form { children, .. } = file.root else {
                unreachable!()
            };
            let dict_id = format!("dict000{bundle_index}.djvi");
            for (index, component) in children.into_iter().enumerate() {
                let Chunk::Form {
                    secondary_id,
                    mut children,
                    ..
                } = component
                else {
                    continue;
                };
                for child in &mut children {
                    if let Chunk::Leaf { id, data } = child {
                        if id == b"INCL" {
                            *data = dict_id.as_bytes().to_vec();
                        }
                    }
                }
                let parts: Vec<_> = children.iter().map(iff::EmitPart::Chunk).collect();
                let emitted = iff::partial_emit(secondary_id, &parts).expect("emit component");
                let shared = secondary_id == *b"DJVI";
                let id = if shared {
                    dict_id.clone()
                } else {
                    format!("d{bundle_index}p{index:04}.djvu")
                };
                writer
                    .add_component(&id, if shared { 0 } else { 1 }, &emitted)
                    .expect("append component");
            }
        }
        writer.finish().expect("finish bundle")
    }

    fn symbol_bundle(symbol_width: u32) -> Vec<u8> {
        let mut page = Pixmap::white(PAGE_W, PAGE_H);
        for y in 40..52 {
            for x in 40..40 + symbol_width {
                page.set_rgb(x, y, 0, 0, 0);
            }
        }
        encode_djvm_layered_shared(&[page.clone(), page], EncodeQuality::Quality, DPI, None, 2)
            .expect("encode shared symbols")
    }

    /// Replace every component ID with distinct non-UTF-8 bytes that collapse
    /// to identical text under lossy UTF-8 decoding.
    fn rewrite_bundle_ids_to_colliding_legacy(bytes: &[u8]) -> Vec<u8> {
        let mut file = iff::parse(bytes).expect("parse container");
        let Chunk::Form { children, .. } = &mut file.root else {
            panic!("expected bundled document");
        };

        let directory = children
            .iter_mut()
            .find_map(|chunk| match chunk {
                Chunk::Leaf { id, data } if id == b"DIRM" => Some(data),
                _ => None,
            })
            .expect("bundled directory");
        let (count, replacements) = replace_directory_ids(directory);

        let mut dictionary_ids = std::collections::BTreeSet::new();
        for chunk in children.iter_mut() {
            let Chunk::Form { children, .. } = chunk else {
                continue;
            };
            for chunk in children {
                if let Chunk::Leaf { id, data } = chunk {
                    if id == b"INCL" {
                        *data = replacements.get(data).expect("dictionary id").clone();
                        dictionary_ids.insert(data.clone());
                    }
                }
            }
        }
        assert!(dictionary_ids.len() >= 2, "exercise distinct shared dictionaries");
        let mut lossy_names = dictionary_ids.iter().map(|id| String::from_utf8_lossy(id));
        let first = lossy_names.next().expect("dictionary reference");
        assert!(lossy_names.all(|name| name == first), "exercise lossy-name collisions");

        let mut out = iff::emit(&file);
        patch_bundled_dirm_offsets(&mut out, count);
        out
    }

    fn replace_directory_ids(data: &mut Vec<u8>) -> (usize, BTreeMap<Vec<u8>, Vec<u8>>) {
        let count = u16::from_be_bytes([data[1], data[2]]) as usize;
        let meta_start = 3 + count * 4;
        let mut meta = bzz::bzz_decode(&data[meta_start..]).expect("decode directory");
        let mut replacements = BTreeMap::new();
        let mut pos = count * 4;
        for index in 0..count {
            let start = pos;
            let original = read_cstr(&meta, &mut pos).expect("id").to_vec();
            let mut legacy = vec![b'x'; original.len()];
            legacy[0] = 0x80 + index as u8;
            meta[start..pos - 1].copy_from_slice(&legacy);
            replacements.insert(original, legacy);
            for mask in [0x80, 0x40] {
                if meta[count * 3 + index] & mask != 0 {
                    read_cstr(&meta, &mut pos).expect("name/title");
                }
            }
        }
        data.truncate(meta_start);
        data.extend(bzz_encode::bzz_encode(&meta));
        (count, replacements)
    }

    #[test]
    fn quarter_turn_renders_match_display_dimensions() {
        let (library, _info, file) = sample(1);
        let mut bytes = std::fs::read(file.path()).expect("read sample");
        let info = bytes
            .windows(8)
            .position(|chunk| chunk == b"INFO\0\0\0\x0a")
            .expect("INFO chunk");

        for rotation in [5, 6] {
            bytes[info + 8 + 9] = rotation;
            std::fs::write(file.path(), &bytes).expect("write rotation");
            let opened = library.open(file.path()).expect("open rotated page");
            let page = opened.pages[0];
            assert_eq!((page.width, page.height), (PAGE_H, PAGE_W));

            let (width, height) = (page.width / 2, page.height / 2);
            let png = library
                .render(opened.id, 0, width, height)
                .expect("render rotated page")
                .expect("current doc");
            let reader = png::Decoder::new(png.as_slice()).read_info().expect("read PNG");
            assert_eq!(
                (reader.info().width, reader.info().height),
                (width, height),
                "rotation flag {rotation} must preserve the requested display size"
            );
        }
    }

    #[test]
    fn reopening_after_a_decode_panic_restores_rendering() {
        let (library, info, file) = sample(1);
        let _ = std::panic::catch_unwind(|| {
            let _guard = library.lock().expect("lock");
            panic!("interrupted decode");
        });
        assert!(library.render(info.id, 0, PAGE_W, PAGE_H).is_err());

        let reopened = library.open(file.path()).expect("reopen");
        assert!(library
            .render(reopened.id, 0, PAGE_W, PAGE_H)
            .expect("render after recovery")
            .is_some());
    }

    /// Without eviction, every rendered page would keep its decoded layers for
    /// the life of the document. Render well past a deliberately tiny budget
    /// and check the retained total is actually pulled back down.
    #[test]
    fn render_cache_is_evicted_down_to_the_budget() {
        const PAGES: usize = 10;
        const BUDGET: usize = 64 * 1024;

        let (library, info, _file) = sample_with_budget(PAGES, BUDGET);

        let mut unbounded = 0usize;
        for index in 0..PAGES {
            library
                .render(info.id, index, PAGE_W, PAGE_H)
                .expect("render")
                .expect("current doc");
            let guard = library.lock().expect("lock");
            let open = guard.as_ref().expect("open");
            // The page just rendered is protected, so the budget can be
            // exceeded by at most that one page's own cache.
            let held = open.doc.render_cache_bytes();
            let current = open.doc.page(index).expect("page").render_cache_bytes();
            assert!(
                held <= BUDGET + current,
                "after page {index}: held {held} bytes against a {BUDGET} budget"
            );
            unbounded += current;
        }

        assert!(
            unbounded > BUDGET,
            "test is vacuous: {PAGES} pages only decode to {unbounded} bytes, under the budget"
        );
    }

    #[test]
    fn clamps_render_sizes() {
        assert_eq!(clamp_render_size(1700, 2200), (1700, 2200));
        assert_eq!(clamp_render_size(0, 0), (1, 1));

        let (w, h) = clamp_render_size(200_000, 100_000);
        assert!((w as u64) * (h as u64) <= MAX_RENDER_PIXELS);
        assert!(w <= MAX_RENDER_DIMENSION && h <= MAX_RENDER_DIMENSION);
        // 2:1 going in, 2:1 coming out.
        assert!(((w as f64 / h as f64) - 2.0).abs() < 0.01);

        let (w, h) = clamp_render_size(50_000, 100);
        assert_eq!(w, MAX_RENDER_DIMENSION);
        assert!(h >= 1);
    }
}
