//! Embrilliance working files (.be), version 015: the final stitches only.
//! The format was worked out from the program and its own exports: see
//! docs/be-format-notes.md, "Phase 2".
//!
//! A clear header, then everything else XORed with an A5/1 keystream: the
//! document's properties, a bzip2 stream (the designs), and a table of
//! property names. Each object keeps its settings and outlines beside the
//! stitches made from them. Only the stitches are read.
//!
//! The header and properties hold the user's registration and local paths:
//! they stay out of names, notes and errors.

use super::{FileThread, StitchBlock, StitchFile, assign_stand_ins};
use crate::geom::P;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;

const MAGIC: &[u8] = b"BRITONLEAPBE";
const VERSION: u16 = 15;
const TABLE: &[u8] = b"IDMDTL";
/// The flag of a record the needle gets to by a jump.
const JUMP: u32 = 2;
/// Coordinates are in 0.025 mm; ours are in 0.1 mm.
const UNIT: f64 = 0.25;

/// Far past any real file.
const MAX_FILE: usize = 64 << 20;
const MAX_UNPACKED: usize = 256 << 20;
const MAX_ENTRIES: usize = 10_000;
const MAX_POINTS: usize = 5_000_000;

/// The keystream: A5/1's registers and feedback, with a key setup of the
/// program's own and no warm-up.
struct Keystream {
    a: u32,
    b: u32,
    c: u32,
}

impl Keystream {
    fn new(meta: u32) -> Self {
        // The key is the table's offset, then the version twice. Its fields
        // overlap in the registers and are ORed, as the program does it.
        let v = u32::from(VERSION);
        let (hi, lo) = (meta.swap_bytes(), (v | (v << 16)).swap_bytes());
        Keystream {
            a: hi >> 13,
            b: (((hi & 0xffff) << 9) | ((lo >> 24) << 5) | ((lo >> 23) & 1)) & 0x3f_ffff,
            c: (lo & 0xffff) | ((lo >> 1) & 0x7f_8000),
        }
    }

    fn byte(&mut self) -> u8 {
        let bit = |r: u32, n: u32| (r >> n) & 1;
        let mut out = 0;
        for _ in 0..8 {
            let (x, y, z) = (bit(self.a, 9), bit(self.b, 11), bit(self.c, 11));
            let most = u32::from(x + y + z >= 2);
            if x == most {
                let f = bit(self.a, 13) ^ bit(self.a, 16) ^ bit(self.a, 17) ^ bit(self.a, 18);
                self.a = ((self.a << 1) & 0x7_ffff) | f;
            }
            if y == most {
                let f = bit(self.b, 12) ^ bit(self.b, 16) ^ bit(self.b, 20) ^ bit(self.b, 21);
                self.b = ((self.b << 1) & 0x3f_ffff) | f;
            }
            if z == most {
                let f = bit(self.c, 17) ^ bit(self.c, 18) ^ bit(self.c, 21) ^ bit(self.c, 22);
                self.c = ((self.c << 1) & 0x7f_ffff) | f;
            }
            out = (out << 1) | ((self.a ^ self.b ^ self.c) & 1) as u8;
        }
        out
    }

    fn apply(mut self, data: &[u8]) -> Vec<u8> {
        data.iter().map(|b| b ^ self.byte()).collect()
    }
}

/// Little-endian fields, with every read checked.
struct Reader<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Reader { d, at: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n);
        let s = end
            .and_then(|end| self.d.get(self.at..end))
            .context("the .be file is damaged or cut short")?;
        self.at += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn len(&mut self) -> Result<usize> {
        Ok(self.u32()? as usize)
    }
    fn array(&mut self, n: usize, size: usize) -> Result<&'a [u8]> {
        self.take(n.checked_mul(size).context("the .be file has an impossible size in it")?)
    }
    fn done(&self) -> bool {
        self.at == self.d.len()
    }

    /// A table with its keys written out: the header, the property names.
    fn table(&mut self) -> Result<HashMap<String, &'a [u8]>> {
        ensure!(self.take(TABLE.len())? == TABLE, "the .be file has no table where one should be");
        let count = self.len()?;
        ensure!(count <= MAX_ENTRIES, "the .be file has an impossible table in it");
        let mut out = HashMap::new();
        for _ in 0..count {
            let n = self.len()?;
            let key = text(self.take(n)?);
            let n = self.len()?;
            out.insert(key, self.take(n)?);
        }
        Ok(out)
    }

    /// Properties, by the names their numbers stand for. (One with a number
    /// that has no name is passed over.)
    fn props<'n>(&mut self, names: &'n HashMap<u16, String>) -> Result<HashMap<&'n str, &'a [u8]>> {
        let mut out = HashMap::new();
        for _ in 0..self.u32()? {
            self.u32()?; // The name's length.
            let id = self.u16()?;
            let n = self.len()?;
            let value = self.take(n)?;
            if let Some(name) = names.get(&id) {
                out.insert(name.as_str(), value);
            }
        }
        Ok(out)
    }
}

/// Text up to its NUL.
fn text(raw: &[u8]) -> String {
    crate::formats::bx::decode_text(raw.split(|&b| b == 0).next().unwrap_or_default())
}

/// The header's table, and the reader at the byte after it.
fn header(data: &[u8]) -> Result<(HashMap<String, &[u8]>, usize)> {
    let mut r = Reader::new(data);
    ensure!(data.starts_with(MAGIC), "not an Embrilliance .be file");
    r.take(MAGIC.len())?;
    let version = r.take(3)?;
    ensure!(
        version.iter().all(u8::is_ascii_digit) && r.take(3)? == b"BE\0",
        "not an Embrilliance .be file"
    );
    let version = String::from_utf8_lossy(version);
    ensure!(
        version.parse() == Ok(VERSION),
        "this .be file is version {version}, and only version 015 can be read. Export it from Embrilliance as PES or DST instead"
    );
    Ok((r.table()?, r.at))
}

/// The designs, unpacked, and the names of the properties in them.
fn unpack(data: &[u8], start: usize) -> Result<(Vec<u8>, HashMap<u16, String>)> {
    use std::io::Read;
    ensure!(data.len() <= MAX_FILE, "the .be file is too large");
    let end = data.len().checked_sub(4).filter(|end| *end > start);
    let end = end.context("the .be file is damaged or cut short")?;
    let meta = !(Reader::new(&data[end..]).u32()? ^ u32::from(VERSION));
    let table = (meta as usize).checked_sub(start).filter(|n| *n > 0 && *n < end - start);
    let table = table.context("the .be file is damaged or cut short")?;
    let plain = Keystream::new(meta).apply(&data[start..end]);

    let mut names = HashMap::new();
    for (name, id) in Reader::new(&plain[table..]).table()? {
        let id = id.try_into().context("the .be file has a damaged table of names")?;
        names.insert(u16::from_le_bytes(id), name);
    }
    let mut r = Reader::new(&plain[..table]);
    r.props(&names)?;
    let size = r.len()?;
    ensure!(size <= MAX_UNPACKED, "the .be file is too large unpacked");
    // (bzip2 without its header. Any block size fits the largest: `BZh9`.)
    let mut out = Vec::new();
    bzip2::read::BzDecoder::new((&b"BZh9"[..]).chain(&plain[r.at..]))
        .take(size as u64 + 1)
        .read_to_end(&mut out)
        .context("unpacking the .be file")?;
    ensure!(out.len() == size, "the .be file doesn't unpack to the size it gives");
    Ok((out, names))
}

/// A stitch record: where it is, and whether the needle jumps there.
type Record = (P, bool);

struct Object {
    stitches: Vec<Vec<Record>>,
    thread: Option<([u8; 3], Option<FileThread>)>,
}

/// A block's records if they're the final stitches. (The others are what
/// those were made from: `original`, `xfrm`, `ltrbase`, `kernOutline`…)
fn block(r: &mut Reader, names: &HashMap<u16, String>) -> Result<Option<Vec<Record>>> {
    let n = r.len()?;
    r.array(n, 4)?; // Always 0.
    let flags = r.array(n, 4)?;
    let (x, y) = (r.array(n, 2)?, r.array(n, 2)?);
    r.array(n, 2)?; // z: 0 in every final stitch.
    let props = r.props(names)?;
    if props.get("sTyp").is_none_or(|v| text(v) != "stitches") {
        return Ok(None);
    }
    // Steps, added up in 16 bits as the program does. Y points up.
    let coords = |d: &[u8]| {
        let mut at = 0i16;
        let (steps, _) = d.as_chunks::<2>();
        steps
            .iter()
            .map(|s| {
                at = at.wrapping_add(i16::from_le_bytes(*s));
                i32::from(at)
            })
            .collect::<Vec<_>>()
    };
    let (flags, _) = flags.as_chunks::<4>();
    let points = coords(x).into_iter().zip(coords(y));
    Ok(Some(
        points
            .zip(flags)
            .map(|((x, y), f)| {
                let p = P::new(f64::from(x) * UNIT, f64::from(-y) * UNIT);
                (p, u32::from_le_bytes(*f) & JUMP != 0)
            })
            .collect(),
    ))
}

fn thread(r: &mut Reader, names: &HashMap<u16, String>) -> Result<([u8; 3], Option<FileThread>)> {
    if r.d[r.at..].starts_with(b"v1") {
        r.take(2)?;
    }
    let rgb = r.take(4)?;
    let n = r.len()?;
    let name = text(r.take(n)?);
    let props = r.props(names)?;
    let prop = |k| props.get(k).map(|v| text(v)).unwrap_or_default();
    let name = if name.trim().is_empty() { prop("Name") } else { name };
    let thread = FileThread::new(&prop("Maker"), "", &prop("otherID"), &name);
    Ok(([rgb[0], rgb[1], rgb[2]], thread))
}

/// Past an image. (From the program's code: no file seen has one.)
fn skip_image(r: &mut Reader) -> Result<()> {
    ensure!(r.take(7)? == b"BBitmap", "the .be file has something in it that can't be read");
    r.take(2)?;
    let w = r.len()?;
    if w != 0 {
        let h = r.len()?;
        let row = w.checked_mul(4).context("the .be file has an impossible image in it")?;
        r.array(h, row)?;
    }
    r.take(14 * 4)?;
    r.table()?;
    Ok(())
}

fn object(r: &mut Reader, names: &HashMap<u16, String>) -> Result<Object> {
    let mut stitches = Vec::new();
    for _ in 0..r.u32()? {
        stitches.extend(block(r, names)?);
    }
    let mut first = None;
    for _ in 0..r.u32()? {
        let t = thread(r, names)?;
        first.get_or_insert(t);
    }
    for _ in 0..r.u32()? {
        skip_image(r)?;
    }
    r.props(names)?;
    Ok(Object { stitches, thread: first })
}

/// The color blocks, built up in sewing order.
#[derive(Default)]
struct Sewing {
    blocks: Vec<StitchBlock>,
    /// The run being sewn, and whether it began with a jump.
    run: Vec<P>,
    jumped: bool,
    records: usize,
}

impl Sewing {
    fn end_run(&mut self) {
        let run = std::mem::take(&mut self.run);
        // (A jump with nothing sewn after it is only travel.)
        if run.is_empty() || (self.jumped && run.len() == 1) {
            return;
        }
        if let Some(b) = self.blocks.last_mut() {
            b.runs.push(run);
            // The file marks a jump, but nothing known in it says the thread
            // is cut. (Embrilliance's own PES export flags jumps as trims, but
            // all of them alike, down to 0.4 mm.) So no cut is claimed, and
            // where to trim is decided as for any jump.
            b.trims.push(false);
        }
    }

    fn add(&mut self, o: Object) {
        if o.stitches.iter().all(Vec::is_empty) {
            return;
        }
        // The thread changes where the color does: neighbors of one color
        // are sewn as one, as the header's count of colors has it.
        let color = o.thread.as_ref().map(|t| t.0);
        let same = self
            .blocks
            .last()
            .is_some_and(|b| b.given == color.is_some() && color.is_none_or(|c| c == b.color));
        if !same {
            self.end_run();
            self.blocks.push(StitchBlock {
                color: color.unwrap_or_default(),
                given: color.is_some(),
                thread: o.thread.and_then(|t| t.1),
                ..Default::default()
            });
        }
        for records in o.stitches {
            self.records += records.len();
            for (i, (p, jump)) in records.into_iter().enumerate() {
                // An object that starts away from where the last one ended is
                // traveled to, flagged or not (as in Embrilliance's export).
                if jump || (i == 0 && self.run.last().is_some_and(|q| *q != p)) {
                    self.end_run();
                    self.jumped = jump;
                } else if self.run.is_empty() {
                    self.jumped = false;
                }
                self.run.push(p);
            }
        }
    }
}

pub fn read(data: &[u8]) -> Result<StitchFile> {
    let (head, start) = header(data)?;
    let (designs, names) = unpack(data, start)?;
    let mut r = Reader::new(&designs);
    let mut sewing = Sewing::default();
    for _ in 0..r.u32()? {
        for _ in 0..r.u32()? {
            sewing.add(object(&mut r, &names)?);
            if sewing.records > MAX_POINTS {
                bail!("the .be file has too many stitches");
            }
        }
        r.props(&names)?;
    }
    ensure!(r.done(), "the .be file has something in it that can't be read");
    sewing.end_run();

    let mut file = StitchFile::default();
    let count = |key: &str| {
        let v: [u8; 4] = (*head.get(key)?).try_into().ok()?;
        Some(u32::from_le_bytes(v) as usize)
    };
    if let Some(n) = count("stitches").filter(|n| *n != sewing.records) {
        file.incomplete = sewing.records < n;
        file.notes.push(format!(
            "Its header says {n} stitches, but {} were found: check the design against Embrilliance.",
            sewing.records
        ));
    }
    if let Some(n) = count("colors").filter(|n| *n != sewing.blocks.len()) {
        file.notes.push(format!(
            "Its header says {n} colors, but {} were found: check the thread colors.",
            sewing.blocks.len()
        ));
    }
    file.blocks = sewing.blocks;
    file.blocks.retain(|b| !b.runs.is_empty());
    assign_stand_ins(&mut file.blocks);
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::formats::read::read_stitch_file;
    use std::io::Write;

    const NAMES: [&str; 4] = ["sTyp", "Name", "Maker", "otherID"];

    fn u32s(v: &[u32]) -> Vec<u8> {
        v.iter().flat_map(|n| n.to_le_bytes()).collect()
    }

    fn table(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = TABLE.to_vec();
        out.extend(u32s(&[entries.len() as u32]));
        for (k, v) in entries {
            out.extend(u32s(&[k.len() as u32 + 1]));
            out.extend(k.as_bytes());
            out.push(0);
            out.extend(u32s(&[v.len() as u32]));
            out.extend(v);
        }
        out
    }

    /// Properties by number: 1 is the first of [`NAMES`]. 99 has no name.
    fn props(entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut out = u32s(&[entries.len() as u32]);
        for (id, v) in entries {
            out.extend(u32s(&[5]));
            out.extend(id.to_le_bytes());
            out.extend(u32s(&[v.len() as u32]));
            out.extend(*v);
        }
        out
    }

    /// A block of records: x, y (file units) and flags.
    fn stitches(kind: &[u8], records: &[(i16, i16, u32)]) -> Vec<u8> {
        let n = records.len();
        let mut out = u32s(&[n as u32]);
        out.extend(vec![0; 4 * n]);
        out.extend(records.iter().flat_map(|r| r.2.to_le_bytes()));
        for axis in [|r: &(i16, i16, u32)| r.0, |r: &(i16, i16, u32)| r.1] {
            let mut at = 0i16;
            for r in records {
                out.extend(axis(r).wrapping_sub(at).to_le_bytes());
                at = axis(r);
            }
        }
        out.extend(vec![0; 2 * n]);
        out.extend(props(&[(99, b"skipped"), (1, kind)]));
        out
    }

    fn thread(v1: bool, rgb: [u8; 3], name: &str) -> Vec<u8> {
        let mut out = if v1 { b"v1".to_vec() } else { Vec::new() };
        out.extend(rgb);
        out.push(0);
        out.extend(u32s(&[name.len() as u32 + 1]));
        out.extend(name.as_bytes());
        out.push(0);
        out.extend(props(&[(3, b"Maker\0"), (4, b"17\0")]));
        out
    }

    fn image() -> Vec<u8> {
        let mut out = b"BBitmap\0\0".to_vec();
        out.extend(u32s(&[2, 3]));
        out.extend([7; 4 * 2 * 3 + 14 * 4]);
        out.extend(table(&[("any", vec![1])]));
        out
    }

    fn object(blocks: &[Vec<u8>], threads: &[Vec<u8>], images: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for list in [blocks, threads, images] {
            out.extend(u32s(&[list.len() as u32]));
            out.extend(list.concat());
        }
        out.extend(props(&[]));
        out
    }

    fn designs(designs: &[&[Vec<u8>]]) -> Vec<u8> {
        let mut out = u32s(&[designs.len() as u32]);
        for objects in designs {
            out.extend(u32s(&[objects.len() as u32]));
            out.extend(objects.concat());
            out.extend(props(&[(99, b"")]));
        }
        out
    }

    fn head(version: &str, count: u32, colors: u32) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(version.as_bytes());
        out.extend(b"BE\0");
        out.extend(table(&[
            ("filename", b"design.be\0".to_vec()),
            ("stitches", u32s(&[count])),
            ("colors", u32s(&[colors])),
        ]));
        out
    }

    /// A whole file round `packed`, which says it's `size` bytes unpacked.
    fn seal(head: Vec<u8>, size: u32, packed: &[u8]) -> Vec<u8> {
        let mut plain = props(&[(99, b"\x01")]);
        plain.extend(u32s(&[size]));
        plain.extend(packed);
        let meta = (head.len() + plain.len()) as u32;
        let ids = (1u16..).zip(NAMES).map(|(i, n)| (n, i.to_le_bytes().to_vec()));
        plain.extend(table(&ids.collect::<Vec<_>>()));
        let mut out = head;
        out.extend(Keystream::new(meta).apply(&plain));
        out.extend((!meta ^ u32::from(VERSION)).to_le_bytes());
        out
    }

    fn pack(data: &[u8]) -> Vec<u8> {
        let mut z = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
        z.write_all(data).unwrap();
        let z = z.finish().unwrap();
        assert_eq!(&z[..4], b"BZh9");
        z[4..].to_vec()
    }

    fn file(count: u32, colors: u32, designs: &[u8]) -> Vec<u8> {
        seal(head("015", count, colors), designs.len() as u32, &pack(designs))
    }

    /// Red (two objects that touch, then one that doesn't), blue, and red
    /// again in a second design.
    fn sample() -> Vec<u8> {
        let red = || thread(true, [200, 0, 1], "Red");
        let first = [
            object(
                &[
                    stitches(b"original\0", &[(9, 9, 0)]),
                    stitches(b"stitches\0", &[(-40, 40, 2), (0, 40, 0), (0, 80, 0), (400, 80, 2), (440, 80, 0)]),
                ],
                &[red(), thread(true, [9, 9, 9], "Unused")],
                &[image()],
            ),
            object(&[stitches(b"stitches\0", &[(440, 80, 0), (480, 81, 0)])], &[red()], &[]),
            object(&[stitches(b"stitches\0", &[(500, 0, 0), (540, 0, 0), (0, 0, 2)])], &[red()], &[]),
            object(
                &[stitches(b"stitches\0", &[(-32000, 0, 2), (32000, 0, 2), (32000, 40, 0)])],
                &[thread(false, [0, 0, 200], "Blue")],
                &[],
            ),
        ];
        let second = [object(&[stitches(b"stitches\0", &[(0, 0, 2), (4, 0, 0)])], &[red()], &[])];
        file(15, 3, &designs(&[&first, &second]))
    }

    #[test]
    fn be_keystream_matches_the_reference_decoder() {
        // From an independent implementation that opens real files.
        let expected = [
            0x0c, 0x42, 0x57, 0x24, 0xa3, 0x2e, 0x4e, 0xb8, 0x70, 0x0e, 0xc1, 0x21, 0xbc, 0xaf, 0x28, 0xdf,
        ];
        assert_eq!(Keystream::new(0x1234_5678).apply(&[0; 16]), expected);
    }

    #[test]
    fn be_header_is_read_by_name() {
        let mut data = head("015", 12, 3);
        let end = data.len();
        data.extend(b"payload");
        let (h, start) = header(&data).unwrap();
        assert_eq!(start, end);
        assert_eq!(h["stitches"], 12u32.to_le_bytes());
        assert_eq!(h["colors"], 3u32.to_le_bytes());
        // An impossible count, and an impossible length.
        for at in [18 + 6, 18 + 10] {
            let mut bad = data.clone();
            bad[at..at + 4].fill(0xff);
            assert!(header(&bad).is_err());
        }
    }

    #[test]
    fn be_other_versions_are_refused_by_name() {
        for v in ["014", "016"] {
            let e = read(&head(v, 0, 0)).unwrap_err().to_string();
            assert!(e.contains(&format!("version {v}")), "{e}");
        }
        for data in [&b""[..], b"#PES0001", b"BRITONLEAPBEabcBE\0", b"BRITONLEAPDIG003"] {
            let e = read(data).unwrap_err().to_string();
            assert!(e.contains("not an Embrilliance"), "{e}");
        }
    }

    #[test]
    fn be_opens_with_its_stitches_threads_and_jumps() {
        let data = sample();
        let f = read_stitch_file(&data, "BE").unwrap();
        assert!(f.opened && !f.incomplete && f.name.is_empty());
        assert_eq!(f.notes, [""; 0]);
        let [red, blue, again] = &f.blocks[..] else {
            panic!("{:?}", f.blocks)
        };
        assert!(f.blocks.iter().all(|b| b.given));
        assert_eq!((red.color, blue.color, again.color), ([200, 0, 1], [0, 0, 200], [200, 0, 1]));
        assert_eq!(red.thread, FileThread::new("Maker", "", "17", "Red"));
        assert_eq!(blue.thread, FileThread::new("Maker", "", "17", "Blue"));
        // Units of 0.1 mm, y down. Objects that touch carry on; one that
        // doesn't is traveled to; a jump to nothing is dropped.
        let p = P::new;
        assert_eq!(
            red.runs,
            [
                vec![p(-10., -10.), p(0., -10.), p(0., -20.)],
                vec![p(100., -20.), p(110., -20.), p(110., -20.), p(120., -20.25)],
                vec![p(125., 0.), p(135., 0.)],
            ]
        );
        assert_eq!(red.trims, [false; 3]);
        // The steps between these wrap round 16 bits.
        assert_eq!(blue.runs, [[p(8000., 0.), p(8000., -10.)]]);

        assert!(crate::formats::READABLE_FORMATS.contains(&"be"));
        let mut doc = Document::empty();
        let added = doc.place_stitch_file(&data, "be", "badge", Default::default()).unwrap();
        assert_eq!(added.len(), 5);
    }

    #[test]
    fn be_counts_that_disagree_with_the_header_are_noted() {
        let one = [object(
            &[stitches(b"stitches\0", &[(0, 0, 0), (4, 0, 0)])],
            &[],
            &[],
        )];
        let f = read(&file(3, 2, &designs(&[&one]))).unwrap();
        assert!(f.incomplete);
        assert_eq!(f.notes.len(), 2);
        assert!(!f.blocks[0].given && f.blocks[0].thread.is_none());
        assert!(!read(&file(1, 1, &designs(&[&one]))).unwrap().incomplete);
    }

    #[test]
    fn be_without_stitches_is_empty() {
        let f = read(&file(0, 0, &designs(&[]))).unwrap();
        assert!(f.blocks.is_empty() && f.notes.is_empty() && !f.incomplete);
    }

    #[test]
    fn be_cut_short_or_damaged_is_an_error_not_a_crash() {
        let data = sample();
        for end in 0..data.len() {
            assert!(read(&data[..end]).is_err(), "accepted the first {end} bytes");
        }
        // Damage may leave something readable, but never panics.
        for i in 0..data.len() {
            for with in [0x00, 0x80, 0xff] {
                let mut bad = data.clone();
                bad[i] = with;
                let _ = read(&bad);
            }
        }
    }

    #[test]
    fn be_impossible_sizes_inside_are_errors() {
        // The designs, cut at every length, but otherwise sealed properly.
        let whole = designs(&[&[object(
            &[stitches(b"stitches\0", &[(0, 0, 2), (4, 0, 0)])],
            &[thread(true, [1, 2, 3], "A")],
            &[image()],
        )]]);
        assert!(read(&file(2, 1, &whole)).is_ok());
        for end in 0..whole.len() {
            assert!(read(&file(2, 1, &whole[..end])).is_err(), "accepted {end} bytes");
        }
        // Every field, as large as it goes.
        for at in 0..whole.len() - 3 {
            let mut bad = whole.clone();
            bad[at..at + 4].fill(0xff);
            let _ = read(&file(2, 1, &bad));
        }
        let mut more = whole.clone();
        more.push(0);
        assert!(read(&file(2, 1, &more)).is_err());
        // The unpacked size: wrong either way, and far too large.
        let n = whole.len() as u32;
        for size in [0, n - 1, n + 1, u32::MAX] {
            assert!(read(&seal(head("015", 2, 1), size, &pack(&whole))).is_err());
        }
        assert!(read(&seal(head("015", 2, 1), n, b"not bzip2")).is_err());
    }
}
