//! ZigZag's machine-file engine as a plain-ABI WebAssembly module: no
//! imports and no generated glue, so any host can run it. `js/index.js`
//! wraps it for JavaScript; use that rather than these functions.
//!
//! Every call that gives something back puts it in one output buffer
//! (`zz_out_ptr`, `zz_out_len`) and returns 0, or puts an error message
//! there and returns 1. Designs read are kept here under a handle (a
//! positive number) until `zz_drop`.
//!
//!   zz_alloc(len) → ptr                 memory for an input (freed by the call it's passed to)
//!   zz_read(bytes, len, ext, len) → handle, or 0 (out: the error)
//!   zz_info(h) → 0 | 1                  out: the design as JSON
//!   zz_check(h) → 0 | 1                 out: the check and what it fixed, as JSON
//!   zz_stitches(h, fixed) → 0 | 1       out: its stitches (see `stitches`)
//!   zz_write(h, ext, len, fixed) → 0 | 1  out: a machine file
//!   zz_drop(h)
//!   zz_version() → 0                    out: the engine's version
//!   zz_formats() → 0                    out: what it reads and writes, as JSON
//!
//! Coordinates given out are millimetres, x to the right and y down, from
//! the design's own origin (as the file had it).

use std::cell::RefCell;
use zigzag::design::Design;
use zigzag::formats::read::{FileThread, read_stitch_file};
use zigzag::formats::{ExportOptions, Lock, LockStyle, write_format_with};
use zigzag::formats::repair::{Checked, check_design, design_of, stats};

/// What it reads, and what it writes.
#[cfg(feature = "cse")]
pub const READS: &[&str] = &zigzag::formats::READABLE_FORMATS;
#[cfg(not(feature = "cse"))]
pub const READS: &[&str] = &["pes", "pec", "dst", "exp", "jef", "vp3", "zhs", "be", "ofm"];
pub const WRITES: &[&str] = &["pes", "pec", "dst", "exp", "jef", "vp3"];

struct Entry {
    format: String,
    /// Each block's thread as the file names it, where it does.
    threads: Vec<Option<FileThread>>,
    /// Each block's colour was given by the file (DST and EXP give none).
    given: Vec<bool>,
    notes: Vec<String>,
    design: Read,
}

/// A design as read, and once it's been asked for, checked too: the
/// original with the fixed one. (Checked when first asked for: showing or
/// converting a file as it is needs neither the check nor a second copy
/// of its stitches.)
enum Read {
    AsRead(Design),
    Checked(Box<Checked>),
}

impl Entry {
    /// The design as it was read.
    fn original(&self) -> &Design {
        match &self.design {
            Read::AsRead(d) => d,
            Read::Checked(c) => &c.original,
        }
    }

    /// The design checked, with its safe fixes made (once, the first time).
    fn checked(&mut self) -> &Checked {
        if let Read::AsRead(d) = &mut self.design {
            let d = std::mem::take(d);
            self.design = Read::Checked(Box::new(check_design(d, self.notes.clone(), &self.format)));
        }
        match &self.design {
            Read::Checked(c) => c,
            Read::AsRead(_) => unreachable!("checked just above"),
        }
    }
}

thread_local! {
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static DESIGNS: RefCell<Vec<Option<Entry>>> = const { RefCell::new(Vec::new()) };
}

// ---- The engine, as plain Rust (tested natively) ----

/// Read a `.ext` machine file into a handle.
pub fn read(bytes: &[u8], ext: &str) -> Result<u32, String> {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    if !READS.contains(&ext.as_str()) {
        return Err(format!("can't read .{ext} files (reads {})", READS.join(", ")));
    }
    let file = read_stitch_file(bytes, &ext).map_err(|e| format!("{e:#}"))?;
    let entry = Entry {
        design: Read::AsRead(design_of(&file)),
        format: ext,
        threads: file.blocks.iter().map(|b| b.thread.clone()).collect(),
        given: file.blocks.iter().map(|b| b.given).collect(),
        notes: file.notes,
    };
    DESIGNS.with(|d| {
        let mut d = d.borrow_mut();
        let i = match d.iter().position(Option::is_none) {
            Some(i) => {
                d[i] = Some(entry);
                i
            }
            None => {
                d.push(Some(entry));
                d.len() - 1
            }
        };
        Ok(i as u32 + 1)
    })
}

pub fn drop_design(h: u32) {
    DESIGNS.with(|d| {
        if let Some(slot) = d.borrow_mut().get_mut((h as usize).wrapping_sub(1)) {
            *slot = None;
        }
    });
}

fn with<T>(h: u32, f: impl FnOnce(&mut Entry) -> Result<T, String>) -> Result<T, String> {
    DESIGNS.with(|d| match d.borrow_mut().get_mut((h as usize).wrapping_sub(1)) {
        Some(Some(e)) => f(e),
        _ => Err(format!("no design {h} (it was dropped, or never read)")),
    })
}

// JSON written by hand: serde_json would add 28 KB to the module.

/// A JSON string.
fn s(v: &str) -> String {
    let mut o = String::with_capacity(v.len() + 2);
    o.push('"');
    for c in v.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A JSON object of (key, JSON value) pairs.
fn obj(fields: &[(&str, String)]) -> String {
    let inner: Vec<String> = fields.iter().map(|(k, v)| format!("{}:{v}", s(k))).collect();
    format!("{{{}}}", inner.join(","))
}

/// A JSON array of JSON values.
fn arr(items: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", items.into_iter().collect::<Vec<_>>().join(","))
}

fn strings(v: &[String]) -> String {
    arr(v.iter().map(|t| s(t)))
}

fn color_hex([r, g, b]: [u8; 3]) -> String {
    s(&format!("#{r:02x}{g:02x}{b:02x}"))
}

/// Design units (tenths of a millimetre) as millimetres, to 0.01 mm.
fn mm(units: f64) -> String {
    let v = (units * 10.0).round() / 100.0;
    if v == 0.0 { "0".into() } else { format!("{v}") }
}

fn stats_json(d: &Design) -> String {
    let st = stats(d);
    let b = d.bounds();
    let bounds = if b.is_empty() {
        "null".to_string()
    } else {
        obj(&[("minX", mm(b.min.x)), ("minY", mm(b.min.y)), ("maxX", mm(b.max.x)), ("maxY", mm(b.max.y))])
    };
    obj(&[
        ("stitches", st.stitches.to_string()),
        ("colors", st.colors.to_string()),
        ("colorChanges", st.color_changes.to_string()),
        ("trims", st.trims.to_string()),
        ("jumps", st.jumps.to_string()),
        ("widthMm", mm(st.width_mm * 10.0)),
        ("heightMm", mm(st.height_mm * 10.0)),
        ("bounds", bounds),
    ])
}

/// The design as it was read: name, format, numbers and threads.
pub fn info(h: u32) -> Result<String, String> {
    with(h, |e| {
        let d = e.original();
        let threads = d.blocks.iter().enumerate().map(|(i, b)| {
            let st: usize = b.runs.iter().map(|r| r.pts.len()).sum();
            let mut t = vec![
                ("color", color_hex(b.color)),
                ("given", e.given.get(i).copied().unwrap_or(false).to_string()),
                ("stitches", st.to_string()),
                ("trims", b.runs.iter().skip(1).filter(|r| r.trim_before).count().to_string()),
                ("jumps", b.runs.iter().skip(1).filter(|r| !r.trim_before).count().to_string()),
            ];
            if let Some(Some(f)) = e.threads.get(i) {
                t.push(("file", obj(&[("brand", s(&f.brand)), ("number", s(&f.number)), ("name", s(&f.name))])));
            }
            #[cfg(feature = "threads")]
            {
                let ((bn, bk), (jn, jk)) = zigzag::formats::charts::nearest_threads(b.color);
                let brother = obj(&[("name", s(bn)), ("number", bk.map_or("null".into(), s))]);
                let janome = obj(&[("name", s(jn)), ("number", s(jk))]);
                t.push(("nearest", obj(&[("brother", brother), ("janome", janome)])));
            }
            obj(&t)
        });
        Ok(obj(&[
            ("name", s(&d.name)),
            ("format", s(&e.format)),
            ("notes", strings(&e.notes)),
            ("stats", stats_json(d)),
            ("threads", arr(threads)),
        ]))
    })
}

/// What's wrong with the file, what was fixed, and whether the fixed
/// design is ready to sew.
pub fn check(h: u32) -> Result<String, String> {
    with(h, |e| {
        let c = e.checked();
        let v = c.verdict();
        let fixes = c.fixes.iter().map(|f| {
            obj(&[("key", s(f.key)), ("count", f.count.to_string()), ("said", s(&f.said))])
        });
        Ok(obj(&[
            ("ready", v.ready.to_string()),
            ("verdict", s(&v.said)),
            ("fixes", arr(fixes)),
            ("remaining", strings(&c.remaining)),
            ("notes", strings(&c.notes)),
            ("before", stats_json(&c.original)),
            ("after", stats_json(&c.fixed)),
            ("hoopMm", c.hoop.map_or("null".into(), |(w, h)| format!("[{w},{h}]"))),
            ("machines", strings(&c.machines)),
        ]))
    })
}

/// The stitches, as little-endian binary:
///
///   u32 blocks
///   per block: u8 r, g, b, 0; u32 runs
///     per run: u32 flags (1: the thread is cut before it), u32 points
///   then every point of every run in order: f32 x, f32 y (mm)
pub fn stitches(h: u32, fixed: bool) -> Result<Vec<u8>, String> {
    with(h, |e| {
        let d = if fixed { &e.checked().fixed } else { e.original() };
        let points: usize = d.blocks.iter().flat_map(|b| &b.runs).map(|r| r.pts.len()).sum();
        let runs: usize = d.blocks.iter().map(|b| b.runs.len()).sum();
        let mut o = Vec::with_capacity(4 + d.blocks.len() * 8 + runs * 8 + points * 8);
        let u32_ = |o: &mut Vec<u8>, v: usize| o.extend_from_slice(&(v as u32).to_le_bytes());
        u32_(&mut o, d.blocks.len());
        for b in &d.blocks {
            o.extend_from_slice(&[b.color[0], b.color[1], b.color[2], 0]);
            u32_(&mut o, b.runs.len());
            for r in &b.runs {
                u32_(&mut o, r.trim_before as usize);
                u32_(&mut o, r.pts.len());
            }
        }
        for p in d.blocks.iter().flat_map(|b| &b.runs).flat_map(|r| &r.pts) {
            o.extend_from_slice(&((p.x / 10.0) as f32).to_le_bytes());
            o.extend_from_slice(&((p.y / 10.0) as f32).to_le_bytes());
        }
        Ok(o)
    })
}

/// The design as a `.ext` machine file: as it was read, or fixed.
pub fn write(h: u32, ext: &str, fixed: bool) -> Result<Vec<u8>, String> {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    if !WRITES.contains(&ext.as_str()) {
        return Err(format!("can't write .{ext} files (writes {})", WRITES.join(", ")));
    }
    with(h, |e| {
        let r = if fixed {
            e.checked().write(&ext)
        } else {
            // As it was: no fixes, and no tie stitches of the writer's.
            let opt = ExportOptions {
                lock: Lock { style: LockStyle::None, ..Lock::default() },
                min_stitch: 0.0,
            };
            write_format_with(e.original(), &ext, &opt)
        };
        r.map_err(|e| format!("{e:#}"))
    })
}

// ---- The plain ABI ----

fn give(r: Result<Vec<u8>, String>) -> i32 {
    let (code, bytes) = match r {
        Ok(b) => (0, b),
        Err(e) => (1, e.into_bytes()),
    };
    OUT.with(|o| *o.borrow_mut() = bytes);
    code
}

/// Takes back memory from `zz_alloc` (the call it was passed to owns it).
unsafe fn take(p: *mut u8, len: usize) -> Vec<u8> {
    if p.is_null() { Vec::new() } else { unsafe { Vec::from_raw_parts(p, len, len.max(1)) } }
}

unsafe fn text(p: *mut u8, len: usize) -> String {
    String::from_utf8_lossy(&unsafe { take(p, len) }).into_owned()
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zz_read(p: *mut u8, len: usize, e: *mut u8, elen: usize) -> u32 {
    let (bytes, ext) = unsafe { (take(p, len), text(e, elen)) };
    match read(&bytes, &ext) {
        Ok(h) => {
            give(Ok(Vec::new()));
            h
        }
        Err(e) => {
            give(Err(e));
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_info(h: u32) -> i32 {
    give(info(h).map(String::into_bytes))
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_check(h: u32) -> i32 {
    give(check(h).map(String::into_bytes))
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_stitches(h: u32, fixed: i32) -> i32 {
    give(stitches(h, fixed != 0))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zz_write(h: u32, e: *mut u8, elen: usize, fixed: i32) -> i32 {
    let ext = unsafe { text(e, elen) };
    give(write(h, &ext, fixed != 0))
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_drop(h: u32) {
    drop_design(h);
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_version() -> i32 {
    give(Ok(env!("ZIGZAG_VERSION").as_bytes().to_vec()))
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_formats() -> i32 {
    let list = |f: &[&str]| arr(f.iter().map(|e| s(e)));
    give(Ok(obj(&[("reads", list(READS)), ("writes", list(WRITES))]).into_bytes()))
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn zz_out_len() -> usize {
    OUT.with(|o| o.borrow().len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use zigzag::design::{Block, Run};
    use zigzag::formats::write_format;
    use zigzag::geom::P;

    fn square() -> Design {
        let run = |pts: Vec<P>, trim_before| Run { pts, trim_before };
        Design {
            name: "square".into(),
            blocks: vec![
                Block {
                    color: [200, 30, 30],
                    runs: vec![run((0..=20).map(|i| P::new(i as f64 * 20.0, 0.0)).collect(), false)],
                },
                Block {
                    color: [20, 40, 160],
                    runs: vec![run((0..=20).map(|i| P::new(0.0, i as f64 * 20.0)).collect(), false)],
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn reads_converts_and_reads_back_every_format() {
        let pes = write_format(&square(), "pes").unwrap();
        let h = read(&pes, "PES").unwrap();
        for ext in WRITES {
            let bytes = write(h, ext, false).unwrap();
            let back = read(&bytes, ext).unwrap();
            let i: Value = serde_json::from_str(&info(back).unwrap()).unwrap();
            assert_eq!(i["threads"].as_array().unwrap().len(), 2, "{ext}: {i}");
            drop_design(back);
        }
        drop_design(h);
        assert!(info(h).is_err());
    }

    #[test]
    fn info_check_and_stitches_agree() {
        let h = read(&write_format(&square(), "dst").unwrap(), ".dst").unwrap();
        let i: Value = serde_json::from_str(&info(h).unwrap()).unwrap();
        assert_eq!(i["format"], "dst");
        let c: Value = serde_json::from_str(&check(h).unwrap()).unwrap();
        assert!(c["verdict"].is_string(), "{c}");
        let s = stitches(h, false).unwrap();
        let blocks = u32::from_le_bytes(s[0..4].try_into().unwrap());
        assert_eq!(blocks as u64, i["threads"].as_array().unwrap().len() as u64);
        let total = i["stats"]["stitches"].as_u64().unwrap() as usize;
        let mut at = 4;
        let mut pts = 0;
        for _ in 0..blocks {
            let runs = u32::from_le_bytes(s[at + 4..at + 8].try_into().unwrap());
            at += 8;
            for _ in 0..runs {
                pts += u32::from_le_bytes(s[at + 4..at + 8].try_into().unwrap()) as usize;
                at += 8;
            }
        }
        assert_eq!(pts, total);
        assert_eq!(s.len(), at + pts * 8);
    }

    #[test]
    fn json_is_valid_whatever_the_names() {
        let mut d = square();
        d.name = "a \"quoted\"\\ name\nwith\tcontrol \u{1} chars".into();
        let h = read(&write_format(&d, "pes").unwrap(), "pes").unwrap();
        let i: Value = serde_json::from_str(&info(h).unwrap()).unwrap();
        assert!(i["name"].as_str().unwrap().starts_with("a \"quote"), "{i}");
        let c: Value = serde_json::from_str(&check(h).unwrap()).unwrap();
        assert!(c["after"]["widthMm"].as_f64().unwrap() > 0.0, "{c}");
    }

    #[test]
    fn unknown_formats_and_bad_files_are_errors() {
        assert!(read(b"hello", "svg").unwrap_err().contains("can't read .svg"));
        assert!(read(b"hello", "pes").is_err());
        let h = read(&write_format(&square(), "pes").unwrap(), "pes").unwrap();
        assert!(write(h, "pen", false).unwrap_err().contains("can't write .pen"));
    }

    /// A file of someone else's: a square sewn over and over, a stitch far
    /// too long, thread carried across with no trim, and the same thread
    /// in two blocks one after another.
    fn messy() -> Design {
        let mut pile = Vec::new();
        for _ in 0..12 {
            for i in 0..=15 {
                pile.push(P::new(0.0, i as f64 * 4.0));
                pile.push(P::new(60.0, i as f64 * 4.0));
            }
        }
        let run = |pts: Vec<P>| Run { pts, trim_before: false };
        Design {
            name: "messy".into(),
            blocks: vec![
                Block { color: [200, 30, 30], runs: vec![run(pile)] },
                Block {
                    color: [200, 30, 30],
                    runs: vec![run(vec![P::new(100.0, 0.0), P::new(130.0, 0.0), P::new(300.0, 0.0)])],
                },
                Block {
                    color: [20, 40, 160],
                    runs: vec![
                        run(vec![P::new(0.0, 100.0), P::new(30.0, 100.0), P::new(60.0, 100.0)]),
                        run(vec![P::new(260.0, 100.0), P::new(290.0, 100.0), P::new(320.0, 100.0)]),
                    ],
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn a_messy_file_is_fixed() {
        let h = read(&write_format(&messy(), "pes").unwrap(), "pes").unwrap();
        let c: Value = serde_json::from_str(&check(h).unwrap()).unwrap();
        let keys: Vec<&str> = c["fixes"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap()).collect();
        assert!(keys.contains(&"join") && keys.contains(&"trim"), "{c}");
        assert_ne!(write(h, "dst", false).unwrap(), write(h, "dst", true).unwrap());
    }

    /// Machine files to compare the WebAssembly with native on, in every
    /// format: a planned design, a plain one and a messy one.
    /// ZZ_CORPUS=dir cargo test -- --ignored samples
    #[test]
    #[ignore]
    fn samples() {
        let dir = std::env::var("ZZ_CORPUS").expect("ZZ_CORPUS");
        std::fs::create_dir_all(&dir).unwrap();
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40mm" height="40mm" viewBox="0 0 40 40"><circle cx="20" cy="20" r="6" fill="none" stroke="#c03" stroke-width="3"/><rect x="4" y="4" width="10" height="10" fill="#036"/></svg>"##;
        let planned = zigzag::document::Document::from_svg(svg, "planned", None).unwrap().plan();
        for (name, d) in [("planned", planned), ("square", square()), ("messy", messy())] {
            for ext in WRITES {
                std::fs::write(format!("{dir}/{name}.{ext}"), write_format(&d, ext).unwrap()).unwrap();
            }
        }
    }

    /// Every output for a folder of machine files, to compare with the
    /// WebAssembly's (test/corpus.mjs): ZZ_CORPUS=dir ZZ_OUT=dir cargo test -- --ignored corpus
    #[test]
    #[ignore]
    fn corpus() {
        let dir = std::env::var("ZZ_CORPUS").expect("ZZ_CORPUS");
        let out = std::env::var("ZZ_OUT").expect("ZZ_OUT");
        std::fs::create_dir_all(&out).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        for p in names {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if !READS.contains(&ext.as_str()) {
                continue;
            }
            let base = p.file_name().unwrap().to_str().unwrap().to_string();
            let h = match read(&std::fs::read(&p).unwrap(), &ext) {
                Ok(h) => h,
                Err(e) => {
                    std::fs::write(format!("{out}/{base}.error"), e).unwrap();
                    continue;
                }
            };
            std::fs::write(format!("{out}/{base}.info.json"), info(h).unwrap()).unwrap();
            std::fs::write(format!("{out}/{base}.check.json"), check(h).unwrap()).unwrap();
            std::fs::write(format!("{out}/{base}.stitches"), stitches(h, false).unwrap()).unwrap();
            std::fs::write(format!("{out}/{base}.fixed.stitches"), stitches(h, true).unwrap()).unwrap();
            for w in WRITES {
                std::fs::write(format!("{out}/{base}.as.{w}"), write(h, w, false).unwrap()).unwrap();
                std::fs::write(format!("{out}/{base}.fixed.{w}"), write(h, w, true).unwrap()).unwrap();
            }
            drop_design(h);
        }
    }
}
