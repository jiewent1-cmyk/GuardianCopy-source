//! Writes a printable A4 report as a PDF with CoreGraphics and CoreText.
//!
//! Text stays vector (selectable, searchable). Only C APIs are used, so it works
//! on any thread and in processes without NSApplication. Layout runs twice: the
//! first pass only measures to learn the page count ("第 x / y 页"), the second
//! draws page by page, so CoreText objects never accumulate.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

pub struct Column {
    pub title: String,
    /// Share of the table width.
    pub weight: f64,
    pub mono: bool,
}

pub struct Row {
    pub cells: Vec<String>,
    /// None = normal.
    pub tone: Option<Tone>,
}

pub struct Doc {
    pub title: String,
    pub headline: String,
    pub detail: String,
    pub tone: Tone,
    pub facts: Vec<(String, String)>,
    pub notes: Vec<String>,
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
    pub footer: String,
}

/// Writes `doc` to `path` atomically: a temp file next to it, then rename.
/// On any error no file is left behind.
pub fn write_pdf(path: &Path, doc: &Doc) -> io::Result<()> {
    let tmp = temp_path(path)?;
    let file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let result = render(file, doc).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn temp_path(path: &Path) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "PDF path has no file name"))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let unique = format!(
        ".{}.{}-{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos
    );
    Ok(path.with_file_name(unique))
}

fn render(file: File, doc: &Doc) -> io::Result<()> {
    let sink = Arc::new(Mutex::new(Sink {
        out: BufWriter::new(file),
        error: None,
    }));
    {
        let _pool = Pool::new();
        let canvas = Canvas::new(&sink, &doc.title)?;
        let layout = Layout::new(doc)?;
        let pages = paginate(&layout)?;
        draw(&canvas, &layout, &pages)?;
        canvas.close();
    }
    let mut sink = sink
        .lock()
        .map_err(|_| io::Error::other("PDF output lock poisoned"))?;
    if let Some(e) = sink.error.take() {
        return Err(e);
    }
    sink.out.flush()?;
    sink.out.get_ref().sync_all()
}

// ---------------------------------------------------------------------------
// Page geometry (points) and colours

const PAGE_W: f64 = 595.28;
const PAGE_H: f64 = 841.89;
const MARGIN: f64 = 40.0;
const CONTENT_W: f64 = PAGE_W - 2.0 * MARGIN;
const BODY_TOP: f64 = 40.0;
const BODY_BOTTOM: f64 = PAGE_H - 48.0;
const FOOTER_RULE_Y: f64 = PAGE_H - 38.0;
const FOOTER_BASELINE: f64 = PAGE_H - 25.0;
const BOX_INSET: f64 = 16.0;
const ACCENT_W: f64 = 3.0;
const LABEL_W: f64 = 92.0;
const CELL_PAD: f64 = 4.0;
const TABLE_GAP: f64 = 16.0;

#[derive(Clone, Copy)]
struct Rgb(f64, f64, f64);

const INK: Rgb = Rgb(0.13, 0.13, 0.15);
const MUTED: Rgb = Rgb(0.42, 0.42, 0.46);
const RULE: Rgb = Rgb(0.86, 0.86, 0.88);
const HEADER_FILL: Rgb = Rgb(0.94, 0.94, 0.95);

impl Tone {
    fn ink(self) -> Rgb {
        match self {
            Tone::Good => Rgb(0.09, 0.50, 0.24),
            Tone::Warn => Rgb(0.72, 0.43, 0.0),
            Tone::Bad => Rgb(0.76, 0.14, 0.14),
        }
    }

    fn tint(self) -> Rgb {
        let Rgb(r, g, b) = self.ink();
        let mix = |c: f64| c * 0.09 + 0.91;
        Rgb(mix(r), mix(g), mix(b))
    }
}

// ---------------------------------------------------------------------------
// Layout: every piece of content becomes a Block made of horizontal strips
// (one text line each). Blocks that fit on a page are kept together; taller
// ones are split between strips, so nothing is ever cut or loops forever.

#[derive(Clone, Copy)]
enum Part {
    Title,
    Headline,
    Detail,
    Fact(usize),
    Note(usize),
    Header,
    Row(usize),
}

struct Cell {
    x: f64,
    ink: Rgb,
    lines: Vec<Line>,
}

struct Block {
    cells: Vec<Cell>,
    line_h: f64,
    /// Offset from the top of a strip to the text baseline.
    baseline: f64,
    pad_top: f64,
    pad_bottom: f64,
    /// Space above the block; dropped at the top of a page.
    gap: f64,
    fill: Option<Rgb>,
    accent: Option<Rgb>,
    rule: bool,
}

impl Block {
    fn new(cells: Vec<Cell>, styles: &[&Style], leading: f64) -> Block {
        let ascent = styles.iter().map(|s| s.ascent).fold(0.0, f64::max);
        let descent = styles.iter().map(|s| s.descent).fold(0.0, f64::max);
        Block {
            cells,
            line_h: ascent + descent + leading,
            baseline: leading / 2.0 + ascent,
            pad_top: 0.0,
            pad_bottom: 0.0,
            gap: 0.0,
            fill: None,
            accent: None,
            rule: false,
        }
    }

    fn strips(&self) -> usize {
        self.cells
            .iter()
            .map(|c| c.lines.len())
            .max()
            .unwrap_or(0)
            .max(1)
    }

    fn height(&self, from: usize, to: usize) -> f64 {
        let top = if from == 0 { self.pad_top } else { 0.0 };
        let bottom = if to == self.strips() {
            self.pad_bottom
        } else {
            0.0
        };
        top + (to - from) as f64 * self.line_h + bottom
    }

    /// Largest `to` such that strips `from..to` fit into `avail`.
    fn fit(&self, from: usize, avail: f64) -> usize {
        let mut to = from;
        while to < self.strips() && self.height(from, to + 1) <= avail + 1e-6 {
            to += 1;
        }
        to
    }

    fn draw(&self, canvas: &Canvas, from: usize, to: usize, y: f64) {
        let h = self.height(from, to);
        if let Some(fill) = self.fill {
            canvas.fill(fill, MARGIN, y, CONTENT_W, h);
        }
        if let Some(accent) = self.accent {
            canvas.fill(accent, MARGIN, y, ACCENT_W, h);
        }
        let mut top = y + if from == 0 { self.pad_top } else { 0.0 };
        for i in from..to {
            for cell in &self.cells {
                if let Some(line) = cell.lines.get(i) {
                    canvas.text(line, cell.ink, cell.x, top + self.baseline);
                }
            }
            top += self.line_h;
        }
        if self.rule && to == self.strips() {
            canvas.fill(RULE, MARGIN, y + h - 0.5, CONTENT_W, 0.5);
        }
    }
}

struct Fonts {
    title: Style,
    headline: Style,
    text: Style,
    small: Style,
    cell: Style,
    cell_bold: Style,
    mono: Style,
    footer: Style,
}

impl Fonts {
    fn new() -> io::Result<Fonts> {
        const REGULAR: &str = "PingFangSC-Regular";
        const BOLD: &str = "PingFangSC-Semibold";
        Ok(Fonts {
            title: Style::new(BOLD, 17.0)?,
            headline: Style::new(BOLD, 20.0)?,
            text: Style::new(REGULAR, 10.0)?,
            small: Style::new(REGULAR, 9.0)?,
            cell: Style::new(REGULAR, 8.0)?,
            cell_bold: Style::new(BOLD, 8.0)?,
            mono: Style::new("Menlo-Regular", 7.5)?,
            footer: Style::new(REGULAR, 7.5)?,
        })
    }
}

struct Layout<'a> {
    doc: &'a Doc,
    fonts: Fonts,
    /// Left edge and width of every column.
    columns: Vec<(f64, f64)>,
}

impl<'a> Layout<'a> {
    fn new(doc: &'a Doc) -> io::Result<Layout<'a>> {
        let weight = |c: &Column| {
            if c.weight.is_finite() && c.weight > 0.0 {
                c.weight
            } else {
                0.0
            }
        };
        let total: f64 = doc.columns.iter().map(weight).sum();
        let mut x = MARGIN;
        let columns = doc
            .columns
            .iter()
            .map(|c| {
                let share = if total > 0.0 {
                    weight(c) / total
                } else {
                    1.0 / doc.columns.len() as f64
                };
                let w = share * CONTENT_W;
                x += w;
                (x - w, w)
            })
            .collect();
        Ok(Layout {
            doc,
            fonts: Fonts::new()?,
            columns,
        })
    }

    fn parts(&self) -> impl Iterator<Item = Part> {
        let rows = if self.columns.is_empty() {
            0
        } else {
            self.doc.rows.len()
        };
        [Part::Title, Part::Headline, Part::Detail]
            .into_iter()
            .chain((0..self.doc.facts.len()).map(Part::Fact))
            .chain((0..self.doc.notes.len()).map(Part::Note))
            .chain((0..rows).map(Part::Row))
    }

    fn block(&self, part: Part) -> io::Result<Block> {
        let (doc, f) = (self.doc, &self.fonts);
        let box_x = MARGIN + BOX_INSET;
        let box_w = CONTENT_W - 2.0 * BOX_INSET;
        Ok(match part {
            Part::Title => Block {
                pad_bottom: 10.0,
                ..Block::new(
                    vec![cell(&doc.title, &f.title, INK, MARGIN, CONTENT_W)?],
                    &[&f.title],
                    2.0,
                )
            },
            Part::Headline => Block {
                pad_top: 12.0,
                pad_bottom: 2.0,
                fill: Some(doc.tone.tint()),
                accent: Some(doc.tone.ink()),
                ..Block::new(
                    vec![cell(
                        &doc.headline,
                        &f.headline,
                        doc.tone.ink(),
                        box_x,
                        box_w,
                    )?],
                    &[&f.headline],
                    2.0,
                )
            },
            Part::Detail => Block {
                pad_bottom: 12.0,
                fill: Some(doc.tone.tint()),
                accent: Some(doc.tone.ink()),
                ..Block::new(
                    vec![cell(&doc.detail, &f.text, INK, box_x, box_w)?],
                    &[&f.text],
                    3.0,
                )
            },
            Part::Fact(i) => {
                let (label, value) = doc
                    .facts
                    .get(i)
                    .map_or(("", ""), |(l, v)| (l.as_str(), v.as_str()));
                let value_x = MARGIN + LABEL_W + 8.0;
                let cells = vec![
                    cell(label, &f.small, MUTED, MARGIN, LABEL_W)?,
                    cell(value, &f.small, INK, value_x, MARGIN + CONTENT_W - value_x)?,
                ];
                Block {
                    gap: if i == 0 { 14.0 } else { 3.0 },
                    ..Block::new(cells, &[&f.small], 2.0)
                }
            }
            Part::Note(i) => {
                let note = doc.notes.get(i).map_or("", String::as_str);
                Block {
                    gap: if i == 0 { 12.0 } else { 3.0 },
                    ..Block::new(
                        vec![cell(note, &f.small, Tone::Bad.ink(), MARGIN, CONTENT_W)?],
                        &[&f.small],
                        2.0,
                    )
                }
            }
            Part::Header => {
                let titles = doc.columns.iter().map(|c| c.title.as_str());
                let cells = self.row_cells(titles, |f, _| (&f.cell_bold, MUTED))?;
                Block {
                    pad_top: 4.0,
                    pad_bottom: 4.0,
                    fill: Some(HEADER_FILL),
                    rule: true,
                    ..Block::new(cells, &[&f.cell_bold], 1.0)
                }
            }
            Part::Row(i) => {
                let row = doc.rows.get(i);
                let texts = row
                    .into_iter()
                    .flat_map(|r| r.cells.iter().map(String::as_str));
                let tone = row.and_then(|r| r.tone);
                let cells = self.row_cells(texts, |f, col| {
                    let mono = doc.columns.get(col).is_some_and(|c| c.mono);
                    let ink = match (col, tone) {
                        (0, Some(t)) => t.ink(),
                        _ => INK,
                    };
                    (if mono { &f.mono } else { &f.cell }, ink)
                })?;
                Block {
                    pad_top: 3.0,
                    pad_bottom: 3.0,
                    fill: match tone {
                        Some(t @ (Tone::Warn | Tone::Bad)) => Some(t.tint()),
                        _ => None,
                    },
                    rule: true,
                    ..Block::new(cells, &[&f.cell, &f.mono], 1.5)
                }
            }
        })
    }

    /// One cell per column; texts beyond the last column are ignored.
    fn row_cells<'t>(
        &self,
        mut texts: impl Iterator<Item = &'t str>,
        style: impl Fn(&Fonts, usize) -> (&Style, Rgb),
    ) -> io::Result<Vec<Cell>> {
        self.columns
            .iter()
            .enumerate()
            .map(|(i, &(x, w))| {
                let (s, ink) = style(&self.fonts, i);
                cell(
                    texts.next().unwrap_or(""),
                    s,
                    ink,
                    x + CELL_PAD,
                    w - 2.0 * CELL_PAD,
                )
            })
            .collect()
    }

    fn footer(&self, canvas: &Canvas, page: usize, total: usize) -> io::Result<()> {
        let style = &self.fonts.footer;
        canvas.fill(RULE, MARGIN, FOOTER_RULE_Y, CONTENT_W, 0.5);
        let number = wrap(&format!("第 {page} / {total} 页"), style, CONTENT_W)?;
        let number_w = number.first().map_or(0.0, Line::width);
        if let Some(line) = number.first() {
            canvas.text(line, MUTED, MARGIN + CONTENT_W - number_w, FOOTER_BASELINE);
        }
        // The footer is meant to be one short line; only its first line is shown.
        let text = wrap(&self.doc.footer, style, CONTENT_W - number_w - 12.0)?;
        if let Some(line) = text.first() {
            canvas.text(line, MUTED, MARGIN, FOOTER_BASELINE);
        }
        Ok(())
    }
}

fn cell(text: &str, style: &Style, ink: Rgb, x: f64, width: f64) -> io::Result<Cell> {
    Ok(Cell {
        x,
        ink,
        lines: wrap(text, style, width)?,
    })
}

// ---------------------------------------------------------------------------
// Pagination (pass 1) and drawing (pass 2)

struct Placed {
    part: Part,
    from: usize,
    to: usize,
    y: f64,
}

#[derive(Default)]
struct Page {
    header_y: Option<f64>,
    placed: Vec<Placed>,
}

struct Pager {
    done: Vec<Page>,
    page: Page,
    y: f64,
    header_h: f64,
}

impl Pager {
    fn new_page(&mut self) {
        self.done.push(std::mem::take(&mut self.page));
        self.y = BODY_TOP;
    }

    fn capacity(&self, row: bool) -> f64 {
        BODY_BOTTOM - BODY_TOP - if row { self.header_h } else { 0.0 }
    }

    fn place(&mut self, part: Part, block: &Block) {
        let row = matches!(part, Part::Row(_));
        let n = block.strips();
        let mut from = 0;
        while from < n {
            let fresh = self.page.placed.is_empty();
            let header = match (row, self.page.header_y, fresh) {
                (true, None, true) => self.header_h,
                (true, None, false) => self.header_h + TABLE_GAP,
                _ => 0.0,
            };
            let gap = if fresh || from > 0 { 0.0 } else { block.gap };
            let to = block.fit(from, BODY_BOTTOM - self.y - header - gap);
            let keep_together = block.height(from, n) <= self.capacity(row);
            if to < n && !fresh && (to == from || keep_together) {
                self.new_page();
                continue;
            }
            // On a fresh page at least one strip is placed, so this always ends.
            let to = to.max(from + 1);
            if header > 0.0 {
                self.page.header_y = Some(self.y + header - self.header_h);
            }
            self.y += header + gap;
            self.page.placed.push(Placed {
                part,
                from,
                to,
                y: self.y,
            });
            self.y += block.height(from, to);
            from = to;
            if from < n {
                self.new_page();
            }
        }
    }
}

fn paginate(layout: &Layout) -> io::Result<Vec<Page>> {
    let header_h = {
        let _pool = Pool::new();
        let header = layout.block(Part::Header)?;
        header.height(0, header.strips())
    };
    let mut pager = Pager {
        done: Vec::new(),
        page: Page::default(),
        y: BODY_TOP,
        header_h,
    };
    for part in layout.parts() {
        let _pool = Pool::new();
        let block = layout.block(part)?;
        pager.place(part, &block);
    }
    pager.new_page();
    Ok(pager.done)
}

fn draw(canvas: &Canvas, layout: &Layout, pages: &[Page]) -> io::Result<()> {
    let header = layout.block(Part::Header)?;
    for (i, page) in pages.iter().enumerate() {
        let _pool = Pool::new();
        canvas.begin_page();
        if let Some(y) = page.header_y {
            header.draw(canvas, 0, header.strips(), y);
        }
        for p in &page.placed {
            layout.block(p.part)?.draw(canvas, p.from, p.to, p.y);
        }
        layout.footer(canvas, i + 1, pages.len())?;
        canvas.end_page();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thin safe wrappers over CoreFoundation / CoreGraphics / CoreText

/// An owned (+1) CoreFoundation reference, released on drop.
struct Cf(NonNull<c_void>);

impl Cf {
    /// Takes ownership of the result of a Create/Copy function.
    fn owned(ptr: ffi::Ref, what: &str) -> io::Result<Cf> {
        NonNull::new(ptr.cast_mut())
            .map(Cf)
            .ok_or_else(|| io::Error::other(format!("could not create {what}")))
    }

    fn ptr(&self) -> ffi::Ref {
        self.0.as_ptr()
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own exactly one reference, obtained from a Create function.
        unsafe { ffi::CFRelease(self.ptr()) }
    }
}

/// Drains objects that system frameworks autorelease internally; threads
/// without a run loop would otherwise keep them until exit.
struct Pool(*mut c_void);

impl Pool {
    fn new() -> Pool {
        // SAFETY: push/pop are balanced by Drop; the raw pointer keeps Pool on this thread.
        Pool(unsafe { ffi::objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: token from the matching push; scoped guards pop in LIFO order.
        unsafe { ffi::objc_autoreleasePoolPop(self.0) }
    }
}

fn cf_string(s: &str) -> io::Result<Cf> {
    let len = isize::try_from(s.len()).map_err(|_| io::Error::other("text too long"))?;
    // SAFETY: the bytes are valid UTF-8 of the given length and are copied.
    let ptr = unsafe { ffi::CFStringCreateWithBytes(ptr::null(), s.as_ptr(), len, ffi::UTF8, 0) };
    Cf::owned(ptr, "string")
}

fn dictionary(keys: &[ffi::Ref], values: &[ffi::Ref]) -> io::Result<Cf> {
    let count = keys.len().min(values.len()) as isize;
    // SAFETY: both arrays hold at least `count` valid CF objects; the standard
    // callbacks retain them for the dictionary's lifetime.
    let ptr = unsafe {
        ffi::CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            count,
            &raw const ffi::kCFTypeDictionaryKeyCallBacks,
            &raw const ffi::kCFTypeDictionaryValueCallBacks,
        )
    };
    Cf::owned(ptr, "dictionary")
}

/// Text attributes for one font; the colour comes from the context fill colour.
struct Style {
    attrs: Cf,
    ascent: f64,
    descent: f64,
}

impl Style {
    fn new(name: &str, size: f64) -> io::Result<Style> {
        let name = cf_string(name)?;
        // SAFETY: valid name; a null matrix means identity. Unknown names fall back
        // to a system font, and CoreText cascades to other fonts for missing glyphs.
        let font = Cf::owned(
            unsafe { ffi::CTFontCreateWithName(name.ptr(), size, ptr::null()) },
            "font",
        )?;
        // SAFETY: font is a valid CTFont.
        let (ascent, descent) = unsafe {
            (
                ffi::CTFontGetAscent(font.ptr()),
                ffi::CTFontGetDescent(font.ptr()),
            )
        };
        // SAFETY: reading immutable framework constants.
        let (font_key, context_key, yes) = unsafe {
            (
                ffi::kCTFontAttributeName,
                ffi::kCTForegroundColorFromContextAttributeName,
                ffi::kCFBooleanTrue,
            )
        };
        let attrs = dictionary(&[font_key, context_key], &[font.ptr(), yes])?;
        Ok(Style {
            attrs,
            ascent,
            descent,
        })
    }
}

struct Line(Cf);

impl Line {
    fn width(&self) -> f64 {
        // SAFETY: valid CTLine; null out-pointers are allowed.
        unsafe {
            ffi::CTLineGetTypographicBounds(
                self.0.ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        }
    }
}

/// Breaks `text` into lines no wider than `width`, at word boundaries where
/// possible and between characters otherwise (hashes, long paths).
fn wrap(text: &str, style: &Style, width: f64) -> io::Result<Vec<Line>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let string = cf_string(text)?;
    // SAFETY: valid string and attribute dictionary; both are copied/retained.
    let attributed = Cf::owned(
        unsafe { ffi::CFAttributedStringCreate(ptr::null(), string.ptr(), style.attrs.ptr()) },
        "attributed string",
    )?;
    // SAFETY: valid attributed string.
    let len = unsafe { ffi::CFAttributedStringGetLength(attributed.ptr()) };
    // SAFETY: valid attributed string.
    let typesetter = Cf::owned(
        unsafe { ffi::CTTypesetterCreateWithAttributedString(attributed.ptr()) },
        "typesetter",
    )?;
    let width = width.max(1.0);
    let mut lines = Vec::new();
    let mut start = 0;
    while start < len {
        // SAFETY: valid typesetter and 0 <= start < len.
        let mut count =
            unsafe { ffi::CTTypesetterSuggestLineBreak(typesetter.ptr(), start, width) };
        if count <= 0 {
            // SAFETY: as above.
            count = unsafe { ffi::CTTypesetterSuggestClusterBreak(typesetter.ptr(), start, width) };
        }
        let count = count.max(1).min(len - start);
        let range = ffi::Range {
            location: start,
            length: count,
        };
        // SAFETY: range lies inside the typesetter's string.
        let line = unsafe { ffi::CTTypesetterCreateLine(typesetter.ptr(), range) };
        lines.push(Line(Cf::owned(line, "text line")?));
        start += count;
    }
    Ok(lines)
}

struct Sink {
    out: BufWriter<File>,
    error: Option<io::Error>,
}

unsafe extern "C" fn put_bytes(info: *mut c_void, buffer: *const c_void, count: usize) -> usize {
    // SAFETY: info is the Arc<Mutex<Sink>> handed to CGDataConsumerCreate and kept
    // alive until release_sink; CoreGraphics passes `count` readable bytes.
    let (sink, data) = unsafe {
        (
            &*info.cast_const().cast::<Mutex<Sink>>(),
            std::slice::from_raw_parts(buffer.cast::<u8>(), count),
        )
    };
    let Ok(mut sink) = sink.lock() else { return 0 };
    if sink.error.is_some() {
        return 0;
    }
    match sink.out.write_all(data) {
        Ok(()) => count,
        Err(e) => {
            sink.error = Some(e);
            0
        }
    }
}

unsafe extern "C" fn release_sink(info: *mut c_void) {
    // SAFETY: balances the Arc::into_raw in Canvas::new; called once by CoreGraphics.
    drop(unsafe { Arc::from_raw(info.cast_const().cast::<Mutex<Sink>>()) });
}

static CALLBACKS: ffi::ConsumerCallbacks = ffi::ConsumerCallbacks {
    put_bytes,
    release: Some(release_sink),
};

const MEDIA_BOX: ffi::Rect = ffi::Rect {
    x: 0.0,
    y: 0.0,
    width: PAGE_W,
    height: PAGE_H,
};

/// A PDF context. Takes top-down coordinates; CoreGraphics is bottom-up.
struct Canvas {
    ctx: Cf,
}

impl Canvas {
    fn new(sink: &Arc<Mutex<Sink>>, title: &str) -> io::Result<Canvas> {
        let info = Arc::into_raw(Arc::clone(sink)).cast_mut().cast::<c_void>();
        // SAFETY: CALLBACKS is static; CoreGraphics calls release_sink when the
        // consumer is destroyed, which frees `info`.
        let consumer = unsafe { ffi::CGDataConsumerCreate(info, &CALLBACKS) };
        if consumer.is_null() {
            // SAFETY: creation failed, so the callback will never run; undo into_raw.
            drop(unsafe { Arc::from_raw(info.cast_const().cast::<Mutex<Sink>>()) });
        }
        let consumer = Cf::owned(consumer, "PDF output")?;
        let title = cf_string(title)?;
        // SAFETY: reading an immutable framework constant.
        let aux = dictionary(&[unsafe { ffi::kCGPDFContextTitle }], &[title.ptr()])?;
        // SAFETY: valid consumer and dictionary; the context retains the consumer.
        let ctx = unsafe { ffi::CGPDFContextCreate(consumer.ptr(), &MEDIA_BOX, aux.ptr()) };
        Ok(Canvas {
            ctx: Cf::owned(ctx, "PDF context")?,
        })
    }

    fn begin_page(&self) {
        let identity = ffi::Transform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        // SAFETY: valid PDF context; null page info uses the media box.
        unsafe {
            ffi::CGPDFContextBeginPage(self.ctx.ptr(), ptr::null());
            ffi::CGContextSetTextMatrix(self.ctx.ptr(), identity);
        }
    }

    fn end_page(&self) {
        // SAFETY: valid PDF context with an open page.
        unsafe { ffi::CGPDFContextEndPage(self.ctx.ptr()) }
    }

    fn close(&self) {
        // SAFETY: valid PDF context; flushes everything to the consumer.
        unsafe { ffi::CGPDFContextClose(self.ctx.ptr()) }
    }

    fn set_fill(&self, Rgb(r, g, b): Rgb) {
        // SAFETY: valid context.
        unsafe { ffi::CGContextSetRGBFillColor(self.ctx.ptr(), r, g, b, 1.0) }
    }

    fn fill(&self, ink: Rgb, x: f64, y: f64, width: f64, height: f64) {
        self.set_fill(ink);
        let rect = ffi::Rect {
            x,
            y: PAGE_H - y - height,
            width,
            height,
        };
        // SAFETY: valid context.
        unsafe { ffi::CGContextFillRect(self.ctx.ptr(), rect) }
    }

    fn text(&self, line: &Line, ink: Rgb, x: f64, baseline: f64) {
        self.set_fill(ink);
        // SAFETY: valid context and line.
        unsafe {
            ffi::CGContextSetTextPosition(self.ctx.ptr(), x, PAGE_H - baseline);
            ffi::CTLineDraw(line.0.ptr(), self.ctx.ptr());
        }
    }
}

#[allow(non_upper_case_globals)]
mod ffi {
    use std::ffi::c_void;

    pub type Ref = *const c_void;
    pub type Index = isize;

    pub const UTF8: u32 = 0x0800_0100;

    #[repr(C)]
    pub struct Range {
        pub location: Index,
        pub length: Index,
    }

    /// CGRect flattened (origin, size); same layout.
    #[repr(C)]
    pub struct Rect {
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64,
    }

    #[repr(C)]
    pub struct Transform {
        pub a: f64,
        pub b: f64,
        pub c: f64,
        pub d: f64,
        pub tx: f64,
        pub ty: f64,
    }

    #[repr(C)]
    pub struct ConsumerCallbacks {
        pub put_bytes: unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> usize,
        pub release: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    #[repr(C)]
    pub struct Opaque {
        _private: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub static kCFTypeDictionaryKeyCallBacks: Opaque;
        pub static kCFTypeDictionaryValueCallBacks: Opaque;
        pub static kCFBooleanTrue: Ref;
        pub fn CFRelease(cf: Ref);
        pub fn CFStringCreateWithBytes(
            alloc: Ref,
            bytes: *const u8,
            len: Index,
            encoding: u32,
            external: u8,
        ) -> Ref;
        pub fn CFDictionaryCreate(
            alloc: Ref,
            keys: *const Ref,
            values: *const Ref,
            count: Index,
            key_callbacks: *const Opaque,
            value_callbacks: *const Opaque,
        ) -> Ref;
        pub fn CFAttributedStringCreate(alloc: Ref, string: Ref, attributes: Ref) -> Ref;
        pub fn CFAttributedStringGetLength(string: Ref) -> Index;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        pub static kCGPDFContextTitle: Ref;
        pub fn CGDataConsumerCreate(info: *mut c_void, callbacks: *const ConsumerCallbacks) -> Ref;
        pub fn CGPDFContextCreate(consumer: Ref, media_box: *const Rect, aux: Ref) -> Ref;
        pub fn CGPDFContextBeginPage(ctx: Ref, page_info: Ref);
        pub fn CGPDFContextEndPage(ctx: Ref);
        pub fn CGPDFContextClose(ctx: Ref);
        pub fn CGContextSetRGBFillColor(ctx: Ref, r: f64, g: f64, b: f64, a: f64);
        pub fn CGContextFillRect(ctx: Ref, rect: Rect);
        pub fn CGContextSetTextMatrix(ctx: Ref, t: Transform);
        pub fn CGContextSetTextPosition(ctx: Ref, x: f64, y: f64);
    }

    #[link(name = "CoreText", kind = "framework")]
    extern "C" {
        pub static kCTFontAttributeName: Ref;
        pub static kCTForegroundColorFromContextAttributeName: Ref;
        pub fn CTFontCreateWithName(name: Ref, size: f64, matrix: *const Transform) -> Ref;
        pub fn CTFontGetAscent(font: Ref) -> f64;
        pub fn CTFontGetDescent(font: Ref) -> f64;
        pub fn CTTypesetterCreateWithAttributedString(string: Ref) -> Ref;
        pub fn CTTypesetterSuggestLineBreak(ts: Ref, start: Index, width: f64) -> Index;
        pub fn CTTypesetterSuggestClusterBreak(ts: Ref, start: Index, width: f64) -> Index;
        pub fn CTTypesetterCreateLine(ts: Ref, range: Range) -> Ref;
        pub fn CTLineDraw(line: Ref, ctx: Ref);
        pub fn CTLineGetTypographicBounds(
            line: Ref,
            ascent: *mut f64,
            descent: *mut f64,
            leading: *mut f64,
        ) -> f64;
    }

    #[link(name = "objc")]
    extern "C" {
        pub fn objc_autoreleasePoolPush() -> *mut c_void;
        pub fn objc_autoreleasePoolPop(pool: *mut c_void);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFURLCreateFromFileSystemRepresentation(
            alloc: ffi::Ref,
            path: *const u8,
            len: ffi::Index,
            is_dir: u8,
        ) -> ffi::Ref;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPDFDocumentCreateWithURL(url: ffi::Ref) -> ffi::Ref;
        fn CGPDFDocumentGetNumberOfPages(doc: ffi::Ref) -> usize;
    }

    #[link(name = "CoreText", kind = "framework")]
    extern "C" {
        fn CTLineGetStringRange(line: ffi::Ref) -> ffi::Range;
    }

    const HASH: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";

    fn page_count(path: &Path) -> usize {
        let bytes = path.as_os_str().as_encoded_bytes();
        // SAFETY: test helper; valid path bytes, results owned by Cf.
        let url = Cf::owned(
            unsafe {
                CFURLCreateFromFileSystemRepresentation(
                    ptr::null(),
                    bytes.as_ptr(),
                    bytes.len() as isize,
                    0,
                )
            },
            "url",
        )
        .expect("url");
        // SAFETY: valid URL.
        let pdf =
            Cf::owned(unsafe { CGPDFDocumentCreateWithURL(url.ptr()) }, "pdf").expect("open pdf");
        // SAFETY: valid PDF document.
        unsafe { CGPDFDocumentGetNumberOfPages(pdf.ptr()) }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdfw-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn sample(rows: usize) -> Doc {
        let long_path = format!(
            "/Volumes/EOS_DIGITAL/DCIM/{}",
            "子目录_ABCDEFGHIJ/".repeat(19)
        );
        assert!(long_path.chars().count() >= 300);
        Doc {
            title: "GuardianCopy 拷卡报告".into(),
            headline: "可以格式化 EOS_DIGITAL".into(),
            detail: "两个目标盘的校验全部一致。".into(),
            tone: Tone::Good,
            facts: vec![
                ("源卡".into(), "EOS_DIGITAL".into()),
                ("路径".into(), long_path.clone()),
                ("BLAKE3".into(), HASH.into()),
            ],
            notes: vec!["请在格式化前安全推出目标盘。".into()],
            columns: vec![
                Column {
                    title: "状态".into(),
                    weight: 1.0,
                    mono: false,
                },
                Column {
                    title: "文件".into(),
                    weight: 3.0,
                    mono: false,
                },
                Column {
                    title: "BLAKE3".into(),
                    weight: 3.0,
                    mono: true,
                },
            ],
            rows: (0..rows)
                .map(|i| Row {
                    cells: vec![
                        "已校验".into(),
                        if i == 7 {
                            long_path.clone()
                        } else {
                            format!("IMG_{i:04}.CR3")
                        },
                        HASH.into(),
                    ],
                    tone: (i % 50 == 3).then_some(Tone::Warn),
                })
                .collect(),
            footer: "GuardianCopy 1.0 · 2026-12-23".into(),
        }
    }

    #[test]
    fn writes_multi_page_pdf() {
        let dir = scratch("multi");
        let path = dir.join("report.pdf");
        let doc = sample(200);
        write_pdf(&path, &doc).expect("write");
        let bytes = fs::read(&path).expect("read back");
        assert!(bytes.starts_with(b"%PDF"));
        let layout = Layout::new(&doc).expect("layout");
        let expected = paginate(&layout).expect("paginate").len();
        assert!(expected > 2);
        assert_eq!(page_count(&path), expected);
        let entries: Vec<_> = fs::read_dir(&dir).expect("list").collect();
        assert_eq!(entries.len(), 1, "temp file left behind");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_unbroken_text_wraps_completely() {
        let fonts = Fonts::new().expect("fonts");
        let path = "/Volumes/卡/".to_string() + &"x".repeat(300);
        for (text, style) in [(HASH, &fonts.mono), (path.as_str(), &fonts.cell)] {
            let lines = wrap(text, style, 120.0).expect("wrap");
            assert!(lines.len() > 1);
            let mut next = 0;
            for line in &lines {
                // SAFETY: valid CTLine.
                let range = unsafe { CTLineGetStringRange(line.0.ptr()) };
                assert_eq!(range.location, next);
                next += range.length;
                assert!(line.width() <= 120.5, "line too wide: {}", line.width());
            }
            assert_eq!(next as usize, text.encode_utf16().count());
        }
    }

    #[test]
    fn block_taller_than_page_is_split() {
        let dir = scratch("tall");
        let path = dir.join("tall.pdf");
        let mut doc = sample(3);
        doc.rows[1].cells[1] = "长".repeat(20_000);
        doc.facts.push(("巨大".into(), "事实 ".repeat(8_000)));
        write_pdf(&path, &doc).expect("write");
        assert!(page_count(&path) > 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_folder_is_an_error() {
        let dir = scratch("missing");
        let path = dir.join("no-such-folder").join("report.pdf");
        assert!(write_pdf(&path, &sample(5)).is_err());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rename_leaves_no_file() {
        let dir = scratch("rename");
        let target = dir.join("report.pdf");
        fs::create_dir(&target).expect("blocker");
        fs::write(target.join("keep"), b"x").expect("blocker content");
        assert!(write_pdf(&target, &sample(5)).is_err());
        assert_eq!(fs::read_dir(&dir).expect("list").count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
