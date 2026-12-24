//! Melco Design Shop designs (.ofm), the kind held in an OLE2 compound file:
//! the final stitches and thread colors only. Worked out from the files.
//!
//! The `EdsIV Object` stream is an MFC archive: a palette, then the design's
//! objects in sewing order, each a list of stitches or a color change. Both
//! lists give their length, so they're read from end to end, with no
//! searching for what looks like an object among the stitches.
//!
//! Anything else in the file (its icon, printer and project settings) is left
//! alone.

use super::{Builder, FileThread, StitchFile};
use anyhow::{Context, Result, bail, ensure};

const CFB_MAGIC: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const STREAM: &str = "EdsIV Object";
/// Far past any real file.
const MAX_FILE: usize = 64 << 20;

const SHORT: &str = "the .ofm file is damaged or cut short";
const NOT_OFM: &str = "not a Melco Design Shop .ofm file";

const STITCH: u8 = 0;
const JUMP: u8 = 4;
/// Begins most lists of stitches, and has no position (it's at 0, 0): what
/// comes next is a new piece, traveled to rather than sewn to, even where
/// that isn't marked as a jump. A list without it carries on from the last.
const START: u8 = 0x20;

/// An MFC archive's tag for an object of a class not met before, whose name
/// follows.
const NEW_CLASS: u16 = 0xffff;

fn u16_at(d: &[u8], at: usize) -> Result<u16> {
    let b = d.get(at..).and_then(|d| d.first_chunk()).context(SHORT)?;
    Ok(u16::from_le_bytes(*b))
}

fn u32_at(d: &[u8], at: usize) -> Result<u32> {
    let b = d.get(at..).and_then(|d| d.first_chunk()).context(SHORT)?;
    Ok(u32::from_le_bytes(*b))
}

fn u32s(d: &[u8]) -> impl Iterator<Item = u32> {
    d.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b))
}

/// A stream or the root in a compound file's directory.
struct Entry {
    name: String,
    kind: u8,
    start: u32,
    size: usize,
}

/// As much of an OLE2 compound file as it takes to read a stream.
struct Compound<'a> {
    d: &'a [u8],
    sector: usize,
    fat: Vec<u32>,
    entries: Vec<Entry>,
}

impl<'a> Compound<'a> {
    const ROOT: u8 = 5;
    const STREAM: u8 = 2;
    /// Sector numbers from here up are marks: the end of a chain, unused…
    const MARKS: u32 = 0xffff_fffa;

    fn open(d: &'a [u8]) -> Result<Self> {
        ensure!(d.starts_with(CFB_MAGIC), NOT_OFM);
        ensure!(d.len() <= MAX_FILE, "the .ofm file is too large");
        let shift = u16_at(d, 0x1e)?;
        ensure!(matches!(shift, 9 | 12), SHORT);
        let mut file = Compound {
            d,
            sector: 1 << shift,
            fat: Vec::new(),
            entries: Vec::new(),
        };

        // Which sectors hold the FAT: 109 in the header, then a chain of
        // sectors of them, each ending in the number of the next.
        let count = u32_at(d, 0x2c)? as usize;
        ensure!(count <= d.len() / file.sector, SHORT);
        let mut tables: Vec<u32> = u32s(d.get(0x4c..0x200).context(SHORT)?).collect();
        let mut next = u32_at(d, 0x44)?;
        while tables.len() < count {
            tables.extend(u32s(file.sector_at(next)?));
            next = tables.pop().context(SHORT)?;
        }
        for &t in &tables[..count] {
            let table = file.sector_at(t)?;
            file.fat.extend(u32s(table));
        }

        let dir = file.chain(u32_at(d, 0x30)?)?;
        for e in dir.as_chunks::<128>().0 {
            let name = usize::from(u16_at(e, 64)?).min(64).saturating_sub(2);
            file.entries.push(Entry {
                name: utf16(&e[..name]),
                kind: e[66],
                start: u32_at(e, 116)?,
                // (The upper half is only for files far too large for here,
                // and old writers leave rubbish in it.)
                size: u32_at(e, 120)? as usize,
            });
        }
        Ok(file)
    }

    /// A sector. (The file's last may be short.)
    fn sector_at(&self, n: u32) -> Result<&'a [u8]> {
        // (The header takes up a sector.)
        let at = (n as usize)
            .checked_add(1)
            .and_then(|n| n.checked_mul(self.sector));
        let d = at
            .and_then(|at| self.d.get(at..))
            .filter(|d| !d.is_empty())
            .context(SHORT)?;
        Ok(&d[..d.len().min(self.sector)])
    }

    /// Everything in the chain of sectors from `start`.
    fn chain(&self, start: u32) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut n = start;
        while n < Self::MARKS {
            out.extend(self.sector_at(n)?);
            // (Longer than the file: it goes round in a circle.)
            ensure!(out.len() <= self.d.len(), SHORT);
            n = *self.fat.get(n as usize).context(SHORT)?;
        }
        Ok(out)
    }

    fn find(&self, name: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.kind == Self::STREAM && e.name == name)
    }

    fn read(&self, e: &Entry) -> Result<Vec<u8>> {
        let mut out = if e.size >= u32_at(self.d, 0x38)? as usize {
            self.chain(e.start)?
        } else {
            self.chain_of_small(e.start, e.size)?
        };
        ensure!(out.len() >= e.size, SHORT);
        out.truncate(e.size);
        Ok(out)
    }

    /// Small streams share one, the root's, in small sectors with a FAT of
    /// their own.
    fn chain_of_small(&self, start: u32, size: usize) -> Result<Vec<u8>> {
        let shift = u16_at(self.d, 0x20)?;
        ensure!((3..=12).contains(&shift), SHORT);
        let small = 1usize << shift;
        let root = self
            .entries
            .iter()
            .find(|e| e.kind == Self::ROOT)
            .context(SHORT)?;
        let shared = self.chain(root.start)?;
        let fat: Vec<u32> = u32s(&self.chain(u32_at(self.d, 0x3c)?)?).collect();
        let mut out = Vec::new();
        let mut n = start;
        while n < Self::MARKS && out.len() < size {
            let at = (n as usize).checked_mul(small).context(SHORT)?;
            let end = at.checked_add(small).context(SHORT)?.min(shared.len());
            out.extend(
                shared
                    .get(at..end)
                    .filter(|s| !s.is_empty())
                    .context(SHORT)?,
            );
            n = *fat.get(n as usize).context(SHORT)?;
        }
        Ok(out)
    }
}

fn utf16(raw: &[u8]) -> String {
    let units = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b));
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// The archive's fields, with every read checked.
struct Reader<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(n);
        let s = end
            .and_then(|end| self.d.get(self.at..end))
            .context(SHORT)?;
        self.at += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        let v = u16_at(self.d, self.at)?;
        self.at += 2;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32> {
        let v = u32_at(self.d, self.at)?;
        self.at += 4;
        Ok(v)
    }
    fn string(&mut self) -> Result<String> {
        ensure!(
            self.take(3)? == b"\xff\xfe\xff",
            "the .ofm file has no text where some should be"
        );
        let n = match self.take(1)?[0] {
            0xff => self.u16()?.into(),
            n => usize::from(n),
        };
        Ok(utf16(self.take(2 * n)?))
    }

    /// To just before the first object of a class, where its list's length
    /// is `back` bytes before the class's tag.
    fn find_class(&mut self, class: &str, back: usize) -> Result<()> {
        // The tag, the class's version (any), and its name with its length.
        let name = [&(class.len() as u16).to_le_bytes(), class.as_bytes()].concat();
        let rest = &self.d[self.at..];
        let found = rest
            .windows(4 + name.len())
            .position(|w| w.starts_with(&NEW_CLASS.to_le_bytes()) && w[4..] == name)
            .and_then(|at| at.checked_sub(back));
        self.at += found.context("the .ofm file has no design in it that can be read")?;
        Ok(())
    }

    /// Past the tag before an object, and its class's name if it's a new one.
    fn tag(&mut self) -> Result<()> {
        match self.u16()? {
            NEW_CLASS => {
                self.u16()?; // The class's version.
                let n = self.u16()?;
                self.take(n.into())?;
            }
            // (A class met before, by a number that differs between files.
            // Without the top bit it would be an object met before.)
            t => {
                ensure!(
                    t & 0x8000 != 0,
                    "the .ofm file has something in it that can't be read"
                );
            }
        }
        Ok(())
    }
}

type Thread = ([u8; 3], Option<FileThread>);

/// The palette's threads: the nth is the nth to be sewn. (There are more
/// than the design uses. Some have no name, and count all the same.)
fn palette(r: &mut Reader) -> Result<Vec<Thread>> {
    r.find_class("CPaletteColor", 2)?;
    let count = r.u16()?;
    let mut out = Vec::new();
    for i in 0..count {
        r.tag()?;
        let c = r.take(4)?;
        r.take(8)?; // Flags, and the thread's number in Melco's own list.
        let name = r.string()?;
        if i == 0 && name.trim().eq_ignore_ascii_case("BLOCK") {
            continue; // A stand-in, not a thread.
        }
        out.push(([c[0], c[1], c[2]], FileThread::new("", "", "", &name)));
    }
    Ok(out)
}

/// The design's objects, in the order they're sewn.
fn objects(r: &mut Reader, bld: &mut Builder) -> Result<()> {
    r.find_class("CDesign", 0)?;
    r.tag()?;
    let count = r.u16()?;
    // Where the needle is, in the file's terms: 0.1 mm, y up.
    let mut at = (0i16, 0i16);
    // The next stitch begins a piece (as a new thread's first does).
    let mut start = true;
    for _ in 0..count {
        r.tag()?;
        r.take(10)?;
        let kind = r.string()?;
        match kind.as_str() {
            "Expanded" => {
                r.take(42)?; // The object's settings.
                let n = r.u32()? as usize;
                let records = r.take(n.checked_mul(5).context(SHORT)?)?;
                for &[op, x0, x1, y0, y1] in records.as_chunks::<5>().0 {
                    let to = (i16::from_be_bytes([x0, x1]), i16::from_be_bytes([y0, y1]));
                    let dx = f64::from(to.0) - f64::from(at.0);
                    let dy = f64::from(at.1) - f64::from(to.1);
                    match op {
                        // (Its first needle position, with nothing sewn yet.)
                        STITCH if start => bld.jump(dx, dy),
                        STITCH => bld.stitch(dx, dy),
                        JUMP => bld.jump(dx, dy),
                        START => {
                            start = true;
                            continue;
                        }
                        _ => {
                            bld.cut_short(format!(
                                "It has a stitch code ZigZag doesn't know (0x{op:02X}): stitches with it were left out."
                            ));
                            continue;
                        }
                    }
                    start = false;
                    at = to;
                }
            }
            "Color Change" => {
                r.take(42)?;
                bld.color_change();
                start = true;
            }
            // There's no telling where one ends.
            _ if bld.blocks.iter().all(|b| b.runs.is_empty()) => {
                bail!("the .ofm file begins with a kind of object ZigZag doesn't know");
            }
            _ => {
                bld.cut_short(
                    "It has a kind of object ZigZag doesn't know: what follows it was left out.",
                );
                break;
            }
        }
    }
    Ok(())
}

fn parse(object: &[u8]) -> Result<StitchFile> {
    let mut r = Reader { d: object, at: 0 };
    let threads = palette(&mut r)?;
    let mut bld = Builder::new();
    objects(&mut r, &mut bld)?;
    let (colors, names): (Vec<_>, Vec<_>) = threads.into_iter().map(|(c, t)| (Some(c), t)).unzip();
    bld.threads = names;
    let (blocks, notes, incomplete) = bld.finish(colors, false);
    Ok(StitchFile {
        name: String::new(),
        blocks,
        notes,
        incomplete,
        opened: false,
    })
}

/// Whether this is a compound file with a Design Shop design in it.
pub fn is_ofm(data: &[u8]) -> bool {
    Compound::open(data).is_ok_and(|f| f.find(STREAM).is_some())
}

pub(super) fn read(data: &[u8]) -> Result<StitchFile> {
    let file = Compound::open(data)?;
    parse(&file.read(file.find(STREAM).context(NOT_OFM)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::formats::read::read_stitch_file;
    use crate::geom::{Bounds, P};

    const END: u32 = 0xffff_fffe;

    fn text(s: &str) -> Vec<u8> {
        let mut out = b"\xff\xfe\xff".to_vec();
        out.push(s.len() as u8);
        out.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        out
    }

    fn new_class(name: &str) -> Vec<u8> {
        [
            b"\xff\xff\x01\x00",
            &(name.len() as u16).to_le_bytes()[..],
            name.as_bytes(),
        ]
        .concat()
    }

    fn object(tag: &[u8], kind: &str) -> Vec<u8> {
        [tag, &[6, 0, 0, 0, 0, 0, 0, 0, 0, 0], &text(kind), &[0; 42]].concat()
    }

    fn stitches(tag: &[u8], records: &[(u8, i16, i16)]) -> Vec<u8> {
        let mut out = object(tag, "Expanded");
        out.extend((records.len() as u32).to_le_bytes());
        for (op, x, y) in records {
            out.push(*op);
            out.extend(x.to_be_bytes());
            out.extend(y.to_be_bytes());
        }
        out
    }

    fn archive(threads: &[([u8; 3], &str)], objects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![3, 0, 0, 0];
        out.extend((threads.len() as u16).to_le_bytes());
        for (i, (rgb, name)) in threads.iter().enumerate() {
            out.extend(if i == 0 {
                new_class("CPaletteColor")
            } else {
                vec![3, 0x80]
            });
            out.extend(rgb);
            // (Seen as 3, 4 and 5.)
            out.extend([0, 3 + i as u8, 0, 0, 0x80, 1, 2, 0, 0]);
            out.extend(text(name));
        }
        out.extend(text("Some Brand"));
        out.extend(new_class("CDesign"));
        out.extend((objects.len() as u16).to_le_bytes());
        out.extend(objects.concat());
        out
    }

    /// Red with a trim and a list that carries on from the last, then an
    /// unnamed green, then blue.
    fn sample() -> Vec<u8> {
        archive(
            &[
                ([200, 0, 1], "Red"),
                ([0, 113, 74], ""),
                ([0, 0, 200], "Blue"),
                ([9, 9, 9], "Spare"),
            ],
            &[
                stitches(
                    &new_class("CExpStitch"),
                    // (Among them, what a text or the end of one looks like.)
                    &[
                        (4, 10, 20),
                        (0, 10, 30),
                        (0, -2, -256),
                        (4, 0, 0),
                        (4, 5, 0),
                        (4, 9, 0),
                        (0, 9, 5),
                    ],
                ),
                stitches(&[0x9c, 0x80], &[(0, 9, 8)]),
                object(&new_class("CColorChange"), "Color Change"),
                stitches(
                    &[0x9c, 0x80],
                    &[(START, 0, 0), (4, -32768, 0), (4, 32767, 0), (0, 32767, 1)],
                ),
                object(&[0xf4, 0x80], "Color Change"),
                stitches(&[0x9c, 0x80], &[(START, 0, 0), (4, 0, 0), (0, 1, 0)]),
                // (Traveled to, though no jump says so.)
                stitches(&[0x9c, 0x80], &[(START, 0, 0), (0, 900, 0), (0, 901, 0)]),
            ],
        )
    }

    /// A compound file with one stream. Small ones go in the shared stream.
    fn compound(name: &str, stream: &[u8]) -> Vec<u8> {
        let small = stream.len() < 4096;
        let (mut sectors, mut fat): (Vec<u8>, Vec<u32>) = (Vec::new(), Vec::new());
        let mut add = |data: &[u8]| {
            let start = fat.len() as u32;
            let n = data.len().div_ceil(512).max(1) as u32;
            fat.extend((1..n).map(|i| start + i).chain([END]));
            sectors.extend(data);
            sectors.resize(fat.len() * 512, 0);
            start
        };
        // (Something first, so that nothing starts at 0.)
        add(b"other");
        let (body, small_fat) = if small {
            // The stream's small sectors, in reverse.
            let mut shared = Vec::new();
            let n = stream.len().div_ceil(64) as u32;
            for part in stream.chunks(64).rev() {
                shared.extend(part);
                shared.resize(shared.len().next_multiple_of(64), 0);
            }
            let links: Vec<u32> = (0..n).map(|i| i.checked_sub(1).unwrap_or(END)).collect();
            let table: Vec<u8> = links.iter().flat_map(|v| v.to_le_bytes()).collect();
            (add(&shared), add(&table))
        } else {
            (add(stream), END)
        };
        let entry = |name: &str, kind: u8, start: u32, size: usize| {
            let mut e = vec![0; 128];
            for (i, u) in name.encode_utf16().enumerate() {
                e[2 * i..2 * i + 2].copy_from_slice(&u.to_le_bytes());
            }
            e[64] = 2 * name.len() as u8 + 2;
            e[66] = kind;
            e[116..120].copy_from_slice(&start.to_le_bytes());
            e[120..124].copy_from_slice(&(size as u32).to_le_bytes());
            e
        };
        let last = (stream.len().div_ceil(64) as u32).saturating_sub(1);
        let mut dir = entry("Root Entry", 5, if small { body } else { END }, 0);
        dir.extend(entry(
            name,
            2,
            if small { last } else { body },
            stream.len(),
        ));
        let dir = add(&dir);

        // The FAT, last: one sector for every 128, its own included.
        let first = fat.len();
        let tables = (1..).find(|n| (first + n).div_ceil(128) <= *n).unwrap();
        fat.extend(vec![0xffff_fffd; tables]);
        fat.resize(tables * 128, 0xffff_ffff);

        let mut out = vec![0; 512];
        out[..8].copy_from_slice(CFB_MAGIC);
        out[0x1e] = 9;
        out[0x20] = 6;
        let mut put = |at: usize, v: u32| out[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0x2c, tables as u32);
        put(0x30, dir);
        put(0x38, 4096);
        put(0x3c, small_fat);
        put(0x44, END);
        for i in 0..109 {
            put(
                0x4c + 4 * i,
                if i < tables {
                    (first + i) as u32
                } else {
                    0xffff_ffff
                },
            );
        }
        out.extend(sectors);
        out.extend(fat.iter().flat_map(|v| v.to_le_bytes()));
        out
    }

    #[test]
    fn ofm_streams_are_read_from_large_and_small_sectors() {
        for n in [0, 1, 64, 65, 512, 4095, 4096, 4097, 200_000] {
            let data: Vec<u8> = (0..n).map(|i| (i / 7) as u8).collect();
            let file = compound(STREAM, &data);
            let file = Compound::open(&file).unwrap();
            assert!(file.find("Design Icon").is_none());
            assert_eq!(
                file.read(file.find(STREAM).unwrap()).unwrap(),
                data,
                "{n} bytes"
            );
        }
    }

    #[test]
    fn ofm_sector_chains_that_go_round_are_errors() {
        let mut data = compound(STREAM, &[7; 5000]);
        let fat = data.len() - 512;
        // The stream's second sector leads back to its first.
        data[fat + 8..fat + 12].copy_from_slice(&1u32.to_le_bytes());
        assert!(read(&data).unwrap_err().to_string().contains("damaged"));
    }

    #[test]
    fn ofm_opens_with_its_stitches_threads_and_jumps() {
        let data = compound(STREAM, &sample());
        assert!(is_ofm(&data));
        let f = read_stitch_file(&data, "OFM").unwrap();
        assert!(f.opened && !f.incomplete && f.name.is_empty());
        assert_eq!(f.notes, [""; 0]);
        let [red, green, blue] = &f.blocks[..] else {
            panic!("{:?}", f.blocks)
        };
        assert!(f.blocks.iter().all(|b| b.given));
        assert_eq!(
            (red.color, green.color, blue.color),
            ([200, 0, 1], [0, 113, 74], [0, 0, 200])
        );
        assert_eq!(red.thread, FileThread::new("", "", "", "Red"));
        assert_eq!(green.thread, None);
        assert_eq!(blue.thread, FileThread::new("", "", "", "Blue"));
        // Units of 0.1 mm, y down.
        let p = P::new;
        assert_eq!(
            red.runs,
            [
                vec![p(10., -20.), p(10., -30.), p(-2., 256.)],
                vec![p(9., 0.), p(9., -5.), p(9., -8.)],
            ]
        );
        assert_eq!(red.trims, [false, true]);
        assert_eq!(green.runs, [[p(32767., 0.), p(32767., -1.)]]);
        assert_eq!(
            blue.runs,
            [[p(0., 0.), p(1., 0.)], [p(900., 0.), p(901., 0.)]]
        );

        assert!(crate::formats::READABLE_FORMATS.contains(&"ofm"));
        let mut doc = Document::empty();
        let added = doc
            .place_stitch_file(&data, "ofm", "badge", Default::default())
            .unwrap();
        assert_eq!(added.len(), 5);
    }

    #[test]
    fn ofm_threads_the_palette_lacks_are_stand_ins() {
        let sewn = |tag: &[u8]| stitches(tag, &[(4, 0, 0), (0, 9, 0)]);
        let change = object(&[0xf4, 0x80], "Color Change");
        let objects = [sewn(&new_class("CExpStitch")), change, sewn(&[0x9c, 0x80])];
        let f = parse(&archive(
            &[([1, 1, 1], " Block "), ([2, 2, 2], "Black")],
            &objects,
        ))
        .unwrap();
        assert_eq!(f.blocks[0].color, [2, 2, 2]);
        assert_eq!((f.blocks[0].given, f.blocks[1].given), (true, false));
    }

    #[test]
    fn ofm_codes_and_objects_that_arent_known_are_noted() {
        let sewn = |tag: &[u8]| stitches(tag, &[(4, 0, 0), (0, 9, 0), (8, 500, 500), (0, 18, 0)]);
        let first = sewn(&new_class("CExpStitch"));
        let threads = [([0; 3], "Black")];
        let f = parse(&archive(&threads, std::slice::from_ref(&first))).unwrap();
        assert!(
            f.incomplete && f.notes.len() == 1 && f.notes[0].contains("0x08"),
            "{:?}",
            f.notes
        );
        assert_eq!(
            f.blocks[0].runs,
            [[P::new(0., 0.), P::new(9., 0.), P::new(18., 0.)]]
        );

        let other = object(&new_class("CStop"), "Stop");
        let f = parse(&archive(
            &threads,
            &[first, other.clone(), sewn(&[0x9c, 0x80])],
        ))
        .unwrap();
        assert!(f.incomplete && f.notes.len() == 2);
        assert_eq!(f.blocks[0].runs[0].len(), 3);
        assert!(parse(&archive(&threads, &[other])).is_err());
    }

    #[test]
    fn ofm_other_files_are_refused() {
        let missing = compound("WordDocument", &sample());
        for data in [&b""[..], b"#PES0001", CFB_MAGIC, &missing] {
            assert!(read(data).is_err() && !is_ofm(data));
        }
        for data in [&b""[..], b"BRITONLEAPBE015", &missing] {
            let e = read(data).unwrap_err().to_string();
            assert!(e.contains("not a Melco"), "{e}");
        }
        assert!(read(&compound(STREAM, b"")).is_err());
        assert!(read(&compound(STREAM, &[0xff; 5000])).is_err());
    }

    #[test]
    fn ofm_cut_short_or_damaged_is_an_error_not_a_crash() {
        let stream = sample();
        assert!(parse(&stream).is_ok());
        for end in 0..stream.len() {
            assert!(
                parse(&stream[..end]).is_err(),
                "accepted the first {end} bytes"
            );
            assert!(read(&compound(STREAM, &stream[..end])).is_err());
        }
        let data = compound(STREAM, &stream);
        for end in (0..data.len()).filter(|end| *end <= data.len() - 512) {
            assert!(
                read(&data[..end]).is_err(),
                "accepted the first {end} bytes"
            );
        }
        // Damage may leave something readable, but never panics.
        for i in 0..data.len() {
            for with in [0x00, 0x01, 0x80, 0xff] {
                let mut bad = data.clone();
                bad[i] = with;
                let _ = read(&bad);
                let end = bad.len().min(i + 4);
                bad[i..end].fill(with);
                let _ = read(&bad);
            }
        }
    }

    /// Real files (a folder named by ZIGZAG_OFM_SAMPLES, not kept in the
    /// repo).
    #[test]
    fn ofm_real_files_read_to_what_they_say_of_themselves() {
        let Some(dir) = std::env::var_os("ZIGZAG_OFM_SAMPLES") else {
            eprintln!("ZIGZAG_OFM_SAMPLES not set: skipped");
            return;
        };
        // Colors, stitches, jumps, and the box in the file's terms: left,
        // bottom, right, top.
        type Known = (&'static str, usize, usize, usize, [i32; 4]);
        let known: [Known; 4] = [
            ("844820c83502246c", 7, 21996, 131, [-1176, -403, 1158, 695]),
            ("c3d9863565df10b9", 14, 63854, 837, [-1004, -744, 1004, 744]),
            ("0a63e3c283c626bf", 8, 24195, 769, [-1074, -221, 1089, 577]),
            ("4c22599a0d507119", 3, 2491, 23, [-135, -319, 135, 319]),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if path
                .extension()
                .is_none_or(|x| !x.eq_ignore_ascii_case("ofm"))
            {
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let data = std::fs::read(&path).unwrap();
            assert!(is_ofm(&data), "{name}");
            let f = read_stitch_file(&data, "ofm").unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!f.incomplete && f.notes.is_empty(), "{name}: {:?}", f.notes);
            assert!(f.blocks.iter().all(|b| b.given), "{name}");

            let file = Compound::open(&data).unwrap();
            let get = |s: &str| file.read(file.find(s).unwrap()).unwrap();
            let ops = ops(&get(STREAM));
            let count = |op: u8| ops.iter().filter(|o| **o == op).count();

            // The file's own summary: its colors, its box, and how many
            // records there are (less one).
            let status = get("Design Status");
            let field = |at: usize| u32_at(&status, at).unwrap();
            assert_eq!(f.blocks.len(), field(0x2c) as usize, "{name}: colors");
            assert_eq!(
                ops.len() - count(0xff),
                field(4) as usize + 1,
                "{name}: records"
            );
            let mut b = Bounds::empty();
            f.blocks
                .iter()
                .flat_map(|b| b.runs.iter().flatten())
                .for_each(|p| b.add(*p));
            let sides = [b.min.x, -b.max.y, b.max.x, -b.min.y];
            let stated = [0x14, 0x18, 0x1c, 0x20].map(|at| field(at) as i32);
            for (got, want) in sides.into_iter().zip(stated) {
                assert!(
                    (got - f64::from(want)).abs() <= 0.5,
                    "{name}: {got} for {want}"
                );
            }

            // Every stitch is there: sewn to (a run is one point longer), or
            // where a piece begins.
            let sewn: usize = f
                .blocks
                .iter()
                .flat_map(|b| &b.runs)
                .map(|r| r.len() - 1)
                .sum();
            let begun = ops
                .windows(2)
                .filter(|w| matches!(w, [START | 0xff, STITCH]))
                .count();
            assert_eq!(sewn + begun, count(STITCH), "{name}: stitches");
            // No stitch goes further than a machine sews at once.
            let runs = f.blocks.iter().flat_map(|b| &b.runs);
            let longest = runs
                .flat_map(|r| r.windows(2))
                .map(|w| w[0].dist(w[1]))
                .fold(0., f64::max);
            assert!(longest <= 127., "{name}: a stitch {longest} long");
            if let Some(k) = known.iter().find(|k| name.contains(k.0)) {
                assert_eq!(
                    (f.blocks.len(), count(STITCH), count(JUMP), stated),
                    (k.1, k.2, k.3, k.4),
                    "{name}"
                );
                assert_eq!(ops[0], JUMP, "{name}");
                assert!(ops[1..].contains(&STITCH));
                seen.insert(k.0);
            }
            // Threads with no name still have their turn.
            if name.contains("c3d9863565df10b9") {
                assert_eq!(f.blocks[3].color, [0x00, 0x71, 0x4a]);
                assert_eq!(f.blocks[13].thread, FileThread::new("", "", "", "Black"));
            }
        }
        assert_eq!(seen.len(), known.len(), "samples missing: only {seen:?}");
    }

    /// Every record's code, in order, with 0xff for a color change.
    fn ops(stream: &[u8]) -> Vec<u8> {
        let mut r = Reader { d: stream, at: 0 };
        r.find_class("CDesign", 0).unwrap();
        r.tag().unwrap();
        let mut out = Vec::new();
        for _ in 0..r.u16().unwrap() {
            r.tag().unwrap();
            r.take(10).unwrap();
            let kind = r.string().unwrap();
            r.take(42).unwrap();
            if kind == "Expanded" {
                let n = r.u32().unwrap() as usize;
                out.extend(r.take(5 * n).unwrap().iter().step_by(5));
            } else {
                out.push(0xff);
            }
        }
        assert_eq!(stream.len() - r.at, 6, "only an empty text and a 0 follow");
        out
    }
}
