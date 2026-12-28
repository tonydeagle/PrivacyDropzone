//! HEIC/HEIF photos and MP4/MOV videos, which share the ISO base media file
//! format: a tree of sized, typed boxes, with tables of absolute file offsets
//! pointing at the compressed media.
//!
//! Cleaning never moves a media byte. Metadata is blanked where it lies and
//! its box relabelled `free` (ignored padding), so every offset stays valid
//! and nothing is re-encoded. `scan` reads only the index boxes and returns a
//! list of edits, so a video of any length is cleaned by copying the file and
//! patching the copy.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
};

use super::{Error, Result};

type Kind4 = [u8; 4];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Heif,
    Video,
}

/// Everything `scan` found that cleaning removes.
#[derive(Debug, Default)]
pub struct Found {
    /// The TIFF data of a photo's Exif item.
    pub exif: Option<Vec<u8>>,
    pub xmp: Vec<Vec<u8>>,
    /// Named text values, such as `make` or `location.ISO6709`.
    pub tags: Vec<(String, String)>,
    /// Creation and modification times in seconds since 1904.
    pub dates: Vec<(&'static str, u64)>,
    /// Anything else, as a label and a description.
    pub blocks: Vec<(String, String)>,
    /// A data track that records positions along the way.
    pub gps_track: bool,
}

impl Found {
    pub fn is_empty(&self) -> bool {
        self.exif.is_none()
            && self.xmp.is_empty()
            && self.tags.is_empty()
            && self.dates.is_empty()
            && self.blocks.is_empty()
    }

    fn block(&mut self, label: impl Into<String>, bytes: u64) {
        self.blocks.push((label.into(), size(bytes)));
    }
}

#[derive(Debug)]
pub struct Scan {
    pub kind: Kind,
    /// Extension for a file whose name does not already have a fitting one.
    pub extension: &'static str,
    pub found: Found,
    pub plan: Plan,
}

/// The edits that clean a file: keep the first `len` bytes, blank `zero`,
/// then write `patches`.
#[derive(Debug, Default)]
pub struct Plan {
    len: u64,
    zero: Vec<Range<u64>>,
    patches: Vec<(u64, Vec<u8>)>,
}

impl Plan {
    /// Writes the cleaned copy of `source` to the empty file `out`, then
    /// scans the result: a copy that still holds metadata, or whose structure
    /// was damaged, is an error rather than an output.
    pub fn write(&self, source: &mut File, out: &mut File) -> Result<()> {
        source.seek(SeekFrom::Start(0))?;
        if io::copy(&mut source.take(self.len), out)? != self.len {
            return Err(Error::Invalid("the file changed while it was being read"));
        }
        static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];
        for range in &self.zero {
            out.seek(SeekFrom::Start(range.start))?;
            let mut left = range.end.min(self.len).saturating_sub(range.start);
            while left > 0 {
                let n = left.min(ZEROS.len() as u64);
                out.write_all(&ZEROS[..n as usize])?;
                left -= n;
            }
        }
        for (offset, bytes) in self.patches.iter().filter(|(offset, _)| *offset < self.len) {
            out.seek(SeekFrom::Start(*offset))?;
            out.write_all(bytes)?;
        }
        if !scan(out)?.is_some_and(|s| s.found.is_empty()) {
            return Err(Error::Invalid("some metadata could not be removed"));
        }
        Ok(())
    }
}

const DAMAGED: Error = Error::Invalid("damaged or truncated file");
/// Index boxes are read into memory; hours of video need a few megabytes.
const MAX_INDEX: u64 = 256 * 1024 * 1024;
/// Discarded boxes up to this size are read to describe what is in them.
const MAX_DESCRIBED: u64 = 16 * 1024 * 1024;

pub fn size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

// --------------------------------------------------------------- reading ---

/// Bounds-checked big-endian reader.
#[derive(Clone)]
struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or(DAMAGED)?;
        self.0 = tail;
        Ok(head)
    }

    /// An unsigned integer of `n` bytes, 0 to 8.
    fn uint(&mut self, n: usize) -> Result<u64> {
        Ok(self
            .take(n)?
            .iter()
            .fold(0, |value, &b| value << 8 | u64::from(b)))
    }

    fn kind(&mut self) -> Result<Kind4> {
        Ok(self.take(4)?.try_into().expect("four bytes"))
    }

    /// Version and flags of a "full box".
    fn full(&mut self) -> Result<(u8, u32)> {
        let word = self.uint(4)? as u32;
        Ok(((word >> 24) as u8, word & 0xff_ffff))
    }
}

/// A box inside data already read, at its absolute file position.
struct Child<'a> {
    kind: Kind4,
    start: u64,
    raw: &'a [u8],
    body: &'a [u8],
}

impl Child<'_> {
    fn body_start(&self) -> u64 {
        self.start + (self.raw.len() - self.body.len()) as u64
    }
}

fn children(data: &[u8], base: u64) -> Result<Vec<Child<'_>>> {
    let mut boxes = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let rest = &data[pos..];
        // QuickTime ends some lists with a zero word.
        if rest.iter().take(8).all(|&b| b == 0) && rest.iter().all(|&b| b == 0) {
            break;
        }
        let mut cur = Cur(rest);
        let mut len = cur.uint(4)?;
        let kind = cur.kind()?;
        if len == 1 {
            len = cur.uint(8)?;
        }
        let header = rest.len() - cur.0.len();
        let len = usize::try_from(len).map_err(|_| DAMAGED)?;
        if len < header || len > rest.len() {
            return Err(DAMAGED);
        }
        boxes.push(Child {
            kind,
            start: base + pos as u64,
            raw: &rest[..len],
            body: &rest[header..len],
        });
        pos += len;
    }
    Ok(boxes)
}

fn make_box(kind: &Kind4, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// A top-level box; its contents stay on disk.
#[derive(Clone, Copy)]
struct Top {
    kind: Kind4,
    start: u64,
    header: u64,
    end: u64,
}

impl Top {
    fn body(&self) -> Range<u64> {
        self.start + self.header..self.end
    }
}

struct Scanner<'r, R> {
    reader: &'r mut R,
    len: u64,
    found: Found,
    plan: Plan,
    /// Sample or item data to blank, except where `keep` overlaps it.
    discard: Vec<Range<u64>>,
    keep: Vec<Range<u64>>,
}

/// Recognises the container from the first bytes of a file.
fn sniff(head: &[u8]) -> Option<(Kind, &'static str)> {
    let kind: Kind4 = head.get(4..8)?.try_into().ok()?;
    match &kind {
        b"ftyp" => match head.get(8..12)? {
            b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" => {
                Some((Kind::Heif, "heic"))
            }
            // AVIF photos and Canon raw photos use the same container.
            b"avif" | b"avis" | b"crx " => None,
            b"qt  " => Some((Kind::Video, "mov")),
            _ => Some((Kind::Video, "mp4")),
        },
        // QuickTime files from before `ftyp` existed.
        b"moov" | b"mdat" | b"wide" | b"free" | b"skip" => Some((Kind::Video, "mov")),
        _ => None,
    }
}

/// Examines a HEIC/HEIF photo or MP4/MOV video. Returns `None` for a file
/// that is something else.
pub fn scan(reader: &mut (impl Read + Seek)) -> Result<Option<Scan>> {
    let len = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(0))?;
    let mut head = Vec::new();
    reader.take(12).read_to_end(&mut head)?;
    let Some((kind, extension)) = sniff(&head) else {
        return Ok(None);
    };
    let mut scanner = Scanner {
        reader,
        len,
        found: Found::default(),
        plan: Plan::default(),
        discard: Vec::new(),
        keep: Vec::new(),
    };
    let (tops, end) = scanner.top_level()?;
    scanner.plan.len = end;
    match kind {
        Kind::Heif => scanner.heif(&tops)?,
        Kind::Video => scanner.video(&tops)?,
    }
    let Scanner { found, plan, .. } = scanner;
    Ok(Some(Scan {
        kind,
        extension,
        found,
        plan,
    }))
}

impl<R: Read + Seek> Scanner<'_, R> {
    fn read(&mut self, range: Range<u64>, limit: u64) -> Result<Vec<u8>> {
        let len = range.end.checked_sub(range.start).ok_or(DAMAGED)?;
        if range.end > self.len {
            return Err(DAMAGED);
        }
        if len > limit {
            return Err(Error::Invalid("the file's index is too large"));
        }
        let mut bytes = vec![0; len as usize];
        self.reader.seek(SeekFrom::Start(range.start))?;
        self.reader.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    /// Lists the top-level boxes and where they end. Data after the last box
    /// belongs to no format and is cut off.
    fn top_level(&mut self) -> Result<(Vec<Top>, u64)> {
        let mut tops: Vec<Top> = Vec::new();
        let mut pos = 0;
        while pos < self.len {
            let head = self.read(pos..self.len.min(pos + 16), 16)?;
            let mut cur = Cur(&head);
            let parsed = (|| {
                let mut size = cur.uint(4)?;
                let kind = cur.kind()?;
                let mut header = 8;
                match size {
                    0 => size = self.len - pos,
                    1 => {
                        size = cur.uint(8)?;
                        header = 16;
                    }
                    _ => {}
                }
                let end = pos.checked_add(size).ok_or(DAMAGED)?;
                if size < header || !kind.iter().all(|b| (0x20..0x7f).contains(b)) {
                    return Err(DAMAGED);
                }
                Ok(Top {
                    kind,
                    start: pos,
                    header,
                    end,
                })
            })();
            match parsed {
                Ok(top) if top.end <= self.len => {
                    pos = top.end;
                    tops.push(top);
                }
                // A known box running past the end means a cut-off file.
                Ok(top) if matches!(&top.kind, b"mdat" | b"moov" | b"moof" | b"meta") => {
                    return Err(DAMAGED);
                }
                _ if tops.iter().any(|t| matches!(&t.kind, b"moov" | b"meta")) => {
                    let rest = self.read(pos..self.len, MAX_DESCRIBED);
                    if rest.map_or(true, |r| r.iter().any(|&b| b != 0)) {
                        self.found.block("Data after the end of the file", self.len - pos);
                    }
                    break;
                }
                _ => return Err(DAMAGED),
            }
        }
        Ok((tops, pos))
    }

    /// Blanks a top-level box, or cuts it off when only discarded boxes
    /// follow it.
    fn drop_top(&mut self, top: &Top, kept_end: u64) -> Result<()> {
        let described = match self.read(top.body(), MAX_DESCRIBED) {
            Ok(body) => {
                self.describe(&top.kind, &body, 0);
                true
            }
            Err(Error::Io(e)) => return Err(e.into()),
            Err(_) => false,
        };
        if !described {
            self.found.block(box_label(&top.kind), top.end - top.start);
        }
        if top.start >= kept_end {
            self.plan.len = self.plan.len.min(top.start);
        } else {
            if !is_padding(&top.kind) {
                self.plan.patches.push((top.start + 4, b"free".to_vec()));
            }
            self.plan.zero.push(top.body());
        }
        Ok(())
    }

    /// Blanks a box inside an index that is otherwise kept.
    fn drop_child(&mut self, child: &Child<'_>) {
        self.describe(&child.kind, child.body, 0);
        if !is_padding(&child.kind) {
            self.plan.patches.push((child.start + 4, b"free".to_vec()));
        }
        self.blank(child, 0);
    }

    /// Zeroes the body of `child` from `from` on, unless it already is zero.
    fn blank(&mut self, child: &Child<'_>, from: usize) {
        if child.body.get(from..).is_some_and(|b| b.iter().any(|&b| b != 0)) {
            let start = child.body_start();
            self.plan
                .zero
                .push(start + from as u64..start + child.body.len() as u64);
        }
    }

    /// Turns `discard` minus `keep` into blanked ranges, so data shared with
    /// something that stays is never damaged. Only media data is touched.
    fn blank_discarded(&mut self, tops: &[Top]) {
        let mut keep = std::mem::take(&mut self.keep);
        keep.sort_by_key(|r| r.start);
        // Merge, so both ends of the kept ranges are in order for searching.
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(keep.len());
        for range in keep {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        let discard = std::mem::take(&mut self.discard);
        for media in tops.iter().filter(|t| &t.kind == b"mdat").map(Top::body) {
            for range in &discard {
                let mut start = range.start.max(media.start);
                let end = range.end.min(media.end);
                let first = merged.partition_point(|k| k.end <= start);
                for kept in &merged[first..] {
                    if kept.start >= end || start >= end {
                        break;
                    }
                    if kept.start > start {
                        self.plan.zero.push(start..kept.start);
                    }
                    start = kept.end;
                }
                if start < end {
                    self.plan.zero.push(start..end);
                }
            }
        }
    }
}

fn is_padding(kind: &Kind4) -> bool {
    matches!(kind, b"free" | b"skip" | b"wide")
}

// ---------------------------------------------------------------- videos ---

enum Rule {
    /// Needed for playback.
    Keep,
    /// Needed for playback, and holds further boxes to check.
    Enter,
    Drop,
}

/// Allowlist of the boxes needed to play a video, by the box they are in.
/// User data, metadata, vendor and unknown boxes are dropped.
fn rule(parent: &Kind4, kind: &Kind4) -> Rule {
    let (enter, keep): (&[&Kind4], &[&Kind4]) = match parent {
        b"moov" => (&[b"trak", b"mvex"], &[b"mvhd", b"iods", b"pssh"]),
        b"trak" => (
            &[b"mdia"],
            &[
                b"tkhd", b"edts", b"tref", b"tapt", b"load", b"trgr", b"clip", b"matt",
            ],
        ),
        b"mdia" => (&[b"minf"], &[b"mdhd", b"hdlr", b"elng"]),
        b"minf" => (
            &[b"stbl", b"dinf"],
            &[
                b"vmhd", b"smhd", b"hmhd", b"sthd", b"nmhd", b"gmhd", b"hdlr",
            ],
        ),
        b"dinf" => (&[], &[b"dref"]),
        b"stbl" => (
            &[],
            &[
                b"stsd", b"stts", b"ctts", b"cslg", b"stss", b"stps", b"stsc", b"stsz", b"stz2",
                b"stco", b"co64", b"sdtp", b"stdp", b"padb", b"sbgp", b"sgpd", b"subs", b"saiz",
                b"saio",
            ],
        ),
        b"mvex" => (&[], &[b"mehd", b"trex", b"leva", b"trep"]),
        b"moof" => (&[b"traf"], &[b"mfhd", b"pssh"]),
        b"traf" => (
            &[],
            &[
                b"tfhd", b"tfdt", b"trun", b"sdtp", b"sbgp", b"sgpd", b"subs", b"saiz", b"saio",
                b"senc",
            ],
        ),
        _ => (&[], &[]),
    };
    if enter.contains(&kind) {
        Rule::Enter
    } else if keep.contains(&kind) {
        Rule::Keep
    } else {
        Rule::Drop
    }
}

struct Track<'a> {
    id: u32,
    handler: Kind4,
    tables: Vec<Child<'a>>,
}

impl<'a> Track<'a> {
    fn parse(trak: &Child<'a>) -> Result<Self> {
        let find = |boxes: Vec<Child<'a>>, kind: &Kind4| {
            boxes.into_iter().find(|b| &b.kind == kind).ok_or(DAMAGED)
        };
        let nested = |parent: &Child<'a>| children(parent.body, parent.body_start());
        let mut tkhd = Cur(find(nested(trak)?, b"tkhd")?.body);
        let (version, _) = tkhd.full()?;
        tkhd.take(if version == 1 { 16 } else { 8 })?;
        let id = tkhd.uint(4)? as u32;
        let mdia = find(nested(trak)?, b"mdia")?;
        let mut hdlr = Cur(find(nested(&mdia)?, b"hdlr")?.body);
        hdlr.take(8)?;
        let handler = hdlr.kind()?;
        let minf = find(nested(&mdia)?, b"minf")?;
        let tables = nested(&find(nested(&minf)?, b"stbl")?)?;
        Ok(Self {
            id,
            handler,
            tables,
        })
    }

    fn table(&self, kind: &Kind4) -> Option<Cur<'a>> {
        self.tables
            .iter()
            .find(|b| &b.kind == kind)
            .map(|b| Cur(b.body))
    }

    /// Format codes of the track's samples, such as `hvc1` or `gpmd`.
    fn formats(&self) -> Vec<Kind4> {
        self.tables
            .iter()
            .find(|b| &b.kind == b"stsd")
            .and_then(|b| children(b.body.get(8..)?, 0).ok())
            .map(|entries| entries.iter().map(|e| e.kind).collect())
            .unwrap_or_default()
    }

    /// Where the track's data lies in the file, from its sample tables.
    fn data(&self) -> Result<Vec<Range<u64>>> {
        let (mut offsets, width) = match (self.table(b"stco"), self.table(b"co64")) {
            (Some(table), _) => (table, 4),
            (_, Some(table)) => (table, 8),
            _ => return Err(DAMAGED),
        };
        offsets.full()?;
        let chunks = offsets.uint(4)?;

        let mut stsc = self.table(b"stsc").ok_or(DAMAGED)?;
        stsc.full()?;
        let mut runs = Vec::new();
        for _ in 0..stsc.uint(4)? {
            runs.push((stsc.uint(4)?, stsc.uint(4)?));
            stsc.take(4)?;
        }

        let (mut sizes, compact) = match (self.table(b"stsz"), self.table(b"stz2")) {
            (Some(table), _) => (table, false),
            (_, Some(table)) => (table, true),
            _ => return Err(DAMAGED),
        };
        sizes.full()?;
        let uniform = sizes.uint(4)?;
        let mut samples = sizes.uint(4)?;
        if compact && uniform != 8 && uniform != 16 {
            return Err(DAMAGED);
        }

        let mut data = Vec::new();
        let mut run = 0;
        for chunk in 1..=chunks {
            let start = offsets.uint(width)?;
            while runs.get(run + 1).is_some_and(|next| next.0 <= chunk) {
                run += 1;
            }
            let count = runs.get(run).ok_or(DAMAGED)?.1.min(samples);
            samples -= count;
            let bytes = if compact || uniform == 0 {
                let width = if compact { uniform as usize / 8 } else { 4 };
                let mut sum = 0u64;
                for _ in 0..count {
                    sum += sizes.uint(width)?;
                }
                sum
            } else {
                count * uniform // both below 2^32
            };
            data.push(start..start.checked_add(bytes).ok_or(DAMAGED)?);
        }
        Ok(data)
    }
}

/// Describes a data track, and whether it records positions.
fn data_track(handler: &Kind4, formats: &[Kind4], stsd: &[u8]) -> (String, bool) {
    let known = |code: &Kind4| match code {
        b"gpmd" => Some(("GoPro telemetry: GPS track and motion sensors", true)),
        b"camm" => Some(("Camera motion and position", true)),
        b"djmd" | b"dbgi" => Some(("DJI flight data", true)),
        b"rtmd" => Some(("Sony recording data", true)),
        b"mebx" => Some((
            "Timed camera data, such as detected faces",
            stsd.windows(8).any(|w| w == b"location"),
        )),
        b"tmcd" => Some(("Timecode, often the time of day", false)),
        _ => None,
    };
    match formats.iter().chain([handler]).find_map(known) {
        Some((text, gps)) => (text.to_string(), gps),
        None => {
            let code = formats.first().unwrap_or(handler);
            (format!("Unknown data ({})", printable(code)), false)
        }
    }
}

/// Whether subtitles are really a position log, as drones write them:
/// "latitude: 51.5", "GPS (0.12, 51.50, 20)".
fn logs_position(text: &[u8]) -> bool {
    let text = text.to_ascii_lowercase();
    [&b"latitude"[..], b"longitude", b"longtitude", b"gps"]
        .iter()
        .any(|word| {
            text.windows(word.len()).enumerate().any(|(i, w)| {
                w == *word
                    && text[i + word.len()..]
                        .iter()
                        .take(4)
                        .find(|b| !matches!(b, b' ' | b':' | b'(' | b'=' | b'[' | b'-' | b'+'))
                        .is_some_and(u8::is_ascii_digit)
            })
        })
}

impl<R: Read + Seek> Scanner<'_, R> {
    fn video(&mut self, tops: &[Top]) -> Result<()> {
        let kept = |kind: &Kind4| {
            matches!(
                kind,
                b"ftyp" | b"moov" | b"mdat" | b"moof" | b"mfra" | b"sidx" | b"ssix" | b"styp" | b"pdin"
            )
        };
        let kept_end = tops
            .iter()
            .filter(|t| kept(&t.kind))
            .map(|t| t.end)
            .max()
            .unwrap_or(0);
        let mut movies = tops.iter().filter(|t| &t.kind == b"moov");
        let (Some(movie), None) = (movies.next(), movies.next()) else {
            return Err(Error::Invalid("no video found in this file"));
        };
        let fragmented = tops.iter().any(|t| &t.kind == b"moof");
        self.movie(movie, fragmented)?;
        for top in tops {
            if &top.kind == b"moof" {
                let body = self.read(top.body(), MAX_INDEX)?;
                self.scrub(b"moof", &body, top.start + top.header, &HashSet::new())?;
            } else if !kept(&top.kind) {
                self.drop_top(top, kept_end)?;
            }
        }
        self.blank_discarded(tops);
        Ok(())
    }

    fn movie(&mut self, movie: &Top, fragmented: bool) -> Result<()> {
        let body = self.read(movie.body(), MAX_INDEX)?;
        let base = movie.start + movie.header;
        let mut dropped = HashSet::new();
        let mut has_video = false;
        let mut names = Vec::new();
        for trak in children(&body, base)?.iter().filter(|b| &b.kind == b"trak") {
            let track = Track::parse(trak)?;
            let mut keep = matches!(&track.handler, b"vide" | b"soun" | b"auxv" | b"pict");
            if matches!(&track.handler, b"text" | b"sbtl" | b"subt" | b"clcp") {
                keep = true;
                let mut text = Vec::new();
                for range in track.data().unwrap_or_default() {
                    if text.len() as u64 >= MAX_DESCRIBED {
                        break;
                    }
                    text.extend(self.read(range, MAX_DESCRIBED)?);
                }
                if logs_position(&text) {
                    self.found.gps_track = true;
                    self.found
                        .blocks
                        .push(("Subtitle track".into(), "Log of GPS positions".into()));
                    keep = false;
                }
            } else if !keep {
                let stsd = track.table(b"stsd").map_or(&[][..], |c| c.0);
                let (text, gps) = data_track(&track.handler, &track.formats(), stsd);
                self.found.gps_track |= gps;
                self.found.blocks.push(("Data track".into(), text));
            }
            if keep {
                has_video |= &track.handler == b"vide";
                // Only guards against blanking shared data, so a table this
                // cannot follow is no reason to refuse the file.
                self.keep.extend(track.data().unwrap_or_default());
                continue;
            }
            if fragmented {
                return Err(Error::Invalid(
                    "streaming-style videos with a separate data track are not supported",
                ));
            }
            self.discard.extend(track.data()?);
            dropped.insert(track.id);
            names.push(trak.start);
        }
        if !has_video {
            return Err(Error::Invalid("no video found in this file"));
        }
        for child in children(&body, base)? {
            if names.contains(&child.start) {
                // Already described as a data track.
                self.plan.patches.push((child.start + 4, b"free".to_vec()));
                self.blank(&child, 0);
            } else {
                self.scrub_child(b"moov", &child, &dropped)?;
            }
        }
        Ok(())
    }

    fn scrub(
        &mut self,
        parent: &Kind4,
        body: &[u8],
        base: u64,
        dropped: &HashSet<u32>,
    ) -> Result<()> {
        for child in children(body, base)? {
            self.scrub_child(parent, &child, dropped)?;
        }
        Ok(())
    }

    fn scrub_child(
        &mut self,
        parent: &Kind4,
        child: &Child<'_>,
        dropped: &HashSet<u32>,
    ) -> Result<()> {
        match rule(parent, &child.kind) {
            Rule::Drop => self.drop_child(child),
            Rule::Enter => self.scrub(&child.kind, child.body, child.body_start(), dropped)?,
            Rule::Keep => match &child.kind {
                b"mvhd" | b"tkhd" | b"mdhd" => self.scrub_times(child)?,
                b"hdlr" => self.scrub_handler(child),
                b"stsd" => self.scrub_formats(child)?,
                b"dref" => self.scrub_references(child)?,
                b"tref" => self.scrub_track_links(child, dropped)?,
                _ => {}
            },
        }
        Ok(())
    }

    fn scrub_times(&mut self, header: &Child<'_>) -> Result<()> {
        let mut cur = Cur(header.body);
        let width = if cur.full()?.0 == 1 { 8 } else { 4 };
        for label in ["Recorded", "Modified"] {
            let seconds = cur.uint(width)?;
            if seconds != 0 && !self.found.dates.contains(&(label, seconds)) {
                self.found.dates.push((label, seconds));
            }
        }
        if header.body[4..4 + 2 * width].iter().any(|&b| b != 0) {
            let start = header.body_start() + 4;
            self.plan.zero.push(start..start + 2 * width as u64);
        }
        Ok(())
    }

    /// Blanks the vendor code and the name, which cameras fill with their
    /// brand. The handler type before them is needed for playback.
    fn scrub_handler(&mut self, handler: &Child<'_>) {
        let name = handler.body.get(24..).unwrap_or_default();
        // QuickTime counts the characters first, MP4 ends them with a zero.
        let name = match name.split_first() {
            Some((&n, rest)) if n as usize == rest.len() => rest,
            _ => name,
        };
        self.tag("track name", &text(name));
        self.blank(handler, 12);
    }

    /// Blanks the vendor and encoder name in each sample description.
    fn scrub_formats(&mut self, stsd: &Child<'_>) -> Result<()> {
        let entries = stsd.body.get(8..).ok_or(DAMAGED)?;
        for entry in children(entries, stsd.body_start() + 8)? {
            let is_video = !matches!(
                &entry.kind,
                b"mp4a" | b"ac-3" | b"ec-3" | b"lpcm" | b"sowt" | b"twos" | b"alac" | b"Opus" | b"enca"
            );
            let field = |range: Range<usize>| entry.body.get(range).unwrap_or_default();
            let start = entry.body_start();
            // Video entries: width and height at 24, one frame per sample at
            // 40, then the encoder name as a counted string of 32 bytes.
            let name = field(42..74);
            if !is_video || name.len() < 32 || field(40..42) != [0, 1] {
                continue;
            }
            let shown = &name[1..=usize::from(name[0]).min(31)];
            if !shown.iter().all(|b| (0x20..0x7f).contains(b)) {
                continue;
            }
            // Players tell these two old codecs apart by name.
            if shown.starts_with(b"Planar Y'CbCr") || shown.starts_with(b"Sorenson") {
                continue;
            }
            self.tag("encoder", &text(shown));
            for range in [12..16, 42..74] {
                if field(range.clone()).iter().any(|&b| b != 0) {
                    self.plan
                        .zero
                        .push(start + range.start as u64..start + range.end as u64);
                }
            }
        }
        Ok(())
    }

    /// Data references say where the media is. Leftover paths are blanked
    /// when it is in this file; a file depending on others is refused.
    fn scrub_references(&mut self, dref: &Child<'_>) -> Result<()> {
        let entries = dref.body.get(8..).ok_or(DAMAGED)?;
        for entry in children(entries, dref.body_start() + 8)? {
            let (_, flags) = Cur(entry.body).full()?;
            let path = &entry.body[4..];
            if path.iter().all(|&b| b == 0) {
                continue;
            }
            if flags & 1 == 0 {
                return Err(Error::Invalid("this video plays media from other files"));
            }
            self.found.block("Original file location", path.len() as u64);
            self.blank(&entry, 4);
        }
        Ok(())
    }

    /// Clears references to dropped tracks; track ID 0 means "none".
    fn scrub_track_links(&mut self, tref: &Child<'_>, dropped: &HashSet<u32>) -> Result<()> {
        for link in children(tref.body, tref.body_start())? {
            let ids: Vec<bool> = link
                .body
                .as_chunks::<4>()
                .0
                .iter()
                .map(|id| dropped.contains(&u32::from_be_bytes(*id)))
                .collect();
            if !ids.is_empty() && ids.iter().all(|&gone| gone) {
                self.plan.patches.push((link.start + 4, b"free".to_vec()));
                self.blank(&link, 0);
                continue;
            }
            for (i, _) in ids.iter().enumerate().filter(|(_, gone)| **gone) {
                let start = link.body_start() + 4 * i as u64;
                self.plan.zero.push(start..start + 4);
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------ describing metadata ---

fn printable(code: &[u8]) -> String {
    code.iter()
        .map(|&b| match b {
            0xa9 => '©',
            0x20..0x7f => char::from(b),
            _ => '?',
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(['\0', ' ', '\n', '\r', '\t'])
        .to_string()
}

fn box_label(kind: &Kind4) -> String {
    match kind {
        b"mpvd" => "Motion photo video".into(),
        b"moov" | b"mdat" | b"moof" => "Embedded video".into(),
        b"prft" => "Recording clock".into(),
        b"uuid" => "Vendor data".into(),
        b"free" | b"skip" | b"wide" => "Leftover data in unused space".into(),
        _ => format!("Vendor data ({})", printable(kind)),
    }
}

/// Plain key for the short codes used in MP4 and QuickTime user data.
fn user_data_key(kind: &Kind4) -> Option<&'static str> {
    Some(match kind {
        b"\xa9xyz" => "location.ISO6709",
        b"\xa9mak" => "make",
        b"\xa9mod" | b"modl" => "model",
        b"\xa9swr" => "software",
        b"\xa9too" | b"\xa9enc" => "encoder",
        b"\xa9day" => "creationdate",
        b"\xa9nam" | b"titl" => "title",
        b"\xa9ART" | b"perf" => "artist",
        b"\xa9aut" | b"auth" => "author",
        b"\xa9cmt" => "comment",
        b"\xa9cpy" | b"cprt" => "copyright",
        b"\xa9des" | b"desc" | b"dscp" => "description",
        b"\xa9alb" => "album",
        b"\xa9gen" => "genre",
        _ => return None,
    })
}

const XMP_UUID: [u8; 16] = *b"\xbe\x7a\xcf\xcb\x97\xa9\x42\xe8\x9c\x71\x99\x94\x91\xe3\xaf\xac";
const C2PA_UUID: [u8; 16] = *b"\xd8\xfe\xc3\xd6\x1b\x0e\x48\x3c\x92\x97\x58\x28\x87\x7e\xc4\x81";

/// Metadata boxes nest only a few levels; deeper is hostile input.
const MAX_DEPTH: u8 = 8;

impl<R: Read + Seek> Scanner<'_, R> {
    fn tag(&mut self, key: &str, value: &str) {
        let tag = (key.to_string(), value.to_string());
        if !value.is_empty() && !self.found.tags.contains(&tag) {
            self.found.tags.push(tag);
        }
    }

    /// Records what a dropped box contains. Contents that cannot be parsed
    /// are listed by size, since they are removed either way.
    fn describe(&mut self, kind: &Kind4, body: &[u8], depth: u8) {
        if body.iter().all(|&b| b == 0) {
            return;
        }
        let parsed = depth < MAX_DEPTH
            && match kind {
                b"udta" => self.describe_user_data(body, depth + 1),
                b"meta" => self.describe_meta(body, depth + 1),
                b"XMP_" => {
                    self.found.xmp.push(body.to_vec());
                    true
                }
                b"uuid" if body.starts_with(&XMP_UUID) => {
                    self.found.xmp.push(body[16..].to_vec());
                    true
                }
                b"uuid" if body.starts_with(&C2PA_UUID) => {
                    self.found.block("C2PA content credentials", body.len() as u64);
                    true
                }
                _ => false,
            };
        if !parsed {
            self.found.block(box_label(kind), body.len() as u64);
        }
    }

    fn describe_user_data(&mut self, body: &[u8], depth: u8) -> bool {
        let Ok(items) = children(body, 0) else {
            return false;
        };
        for item in items {
            if &item.kind == b"loci" {
                if let Some(location) = loci(item.body) {
                    self.tag("location.ISO6709", &location);
                    continue;
                }
            } else if let Some(key) = user_data_key(&item.kind) {
                self.tag(key, &user_text(&item));
                continue;
            }
            self.describe(&item.kind, item.body, depth);
        }
        true
    }

    /// Lists the key/value pairs of an Apple or Android `meta` box.
    fn describe_meta(&mut self, body: &[u8], depth: u8) -> bool {
        // QuickTime leaves out the version word that MP4 has.
        let body = match body.get(4..8) {
            Some(b"hdlr") => body,
            _ => body.get(4..).unwrap_or_default(),
        };
        let Ok(boxes) = children(body, 0) else {
            return false;
        };
        let keys = boxes
            .iter()
            .find(|b| &b.kind == b"keys")
            .and_then(|b| children(b.body.get(8..)?, 0).ok())
            .unwrap_or_default();
        for child in &boxes {
            match &child.kind {
                b"hdlr" | b"keys" => {}
                b"ilst" => {
                    let Ok(items) = children(child.body, 0) else {
                        return false;
                    };
                    for item in items {
                        let index = u32::from_be_bytes(item.kind) as usize;
                        let key = match index.checked_sub(1).and_then(|i| keys.get(i)) {
                            Some(key) => text(key.body),
                            None => match user_data_key(&item.kind) {
                                Some(key) => key.to_string(),
                                None => printable(&item.kind),
                            },
                        };
                        let key = key
                            .trim_start_matches("com.apple.quicktime.")
                            .trim_start_matches("com.android.");
                        self.tag(key, &item_value(&item));
                    }
                }
                b"iloc" => {
                    if let Ok(items) = Locations::parse(child.body) {
                        self.discard.extend(
                            items
                                .entries
                                .into_iter()
                                .filter(|l| l.method == 0)
                                .flat_map(|l| l.extents),
                        );
                    }
                }
                b"xml " => self.found.block("Camera recording notes (XML)", child.body.len() as u64),
                _ => self.describe(&child.kind, child.body, depth),
            }
        }
        true
    }
}

/// The value of one user data entry: a `data` box, or QuickTime text led by
/// its length and language, or MP4 text led by a version and language.
fn user_text(item: &Child<'_>) -> String {
    if item.body.get(4..8) == Some(b"data") {
        return item_value(item);
    }
    let counted = item
        .body
        .first_chunk::<2>()
        .and_then(|n| item.body.get(4..4 + usize::from(u16::from_be_bytes(*n))));
    match counted {
        Some(value) if item.kind[0] == 0xa9 => text(value),
        _ if item.kind[0] != 0xa9 && item.body.starts_with(&[0; 4]) => {
            text(item.body.get(6..).unwrap_or_default())
        }
        _ => text(item.body),
    }
}

/// The value of an `ilst` entry, by its declared type.
fn item_value(item: &Child<'_>) -> String {
    let data = children(item.body, 0)
        .ok()
        .and_then(|boxes| boxes.into_iter().find(|b| &b.kind == b"data"));
    let Some(data) = data.map(|d| d.body).filter(|d| d.len() > 8) else {
        return size(item.body.len() as u64);
    };
    let (kind, value) = (data[3], &data[8..]);
    match (kind, value.len()) {
        (1, _) => text(value),
        (13 | 14 | 27, n) => format!("Picture, {}", size(n as u64)),
        (21 | 22 | 65..=67 | 74 | 75..=78, n @ 1..=8) => {
            let number = Cur(value).uint(n).unwrap_or(0);
            let shift = 64 - 8 * n as u32;
            match kind {
                22 | 75..=78 => number.to_string(),
                _ => ((number << shift) as i64 >> shift).to_string(),
            }
        }
        (23, 4) => f32::from_be_bytes(value.try_into().expect("four bytes")).to_string(),
        (24, 8) => f64::from_be_bytes(value.try_into().expect("eight bytes")).to_string(),
        (_, n) => size(n as u64),
    }
}

/// The 3GPP location box as an ISO 6709 string.
fn loci(body: &[u8]) -> Option<String> {
    let name = body.get(6..)?;
    let end = name.iter().position(|&b| b == 0)?;
    let mut cur = Cur(name.get(end + 2..)?);
    let mut fixed = || Some(f64::from(cur.uint(4).ok()? as u32 as i32) / 65536.0);
    let (lon, lat) = (fixed()?, fixed()?);
    Some(format!("{lat:+09.5}{lon:+010.5}/"))
}

// ---------------------------------------------------------------- photos ---

struct Location {
    id: u32,
    /// 0: offsets into the file, 1: into the `idat` box.
    method: u8,
    external: bool,
    extents: Vec<Range<u64>>,
    raw: Vec<u8>,
}

/// The item location table. Entries keep their original bytes so the table
/// can be written back without the dropped items.
struct Locations {
    head: [u8; 6],
    entries: Vec<Location>,
}

impl Locations {
    fn parse(body: &[u8]) -> Result<Self> {
        let mut cur = Cur(body);
        let (version, _) = cur.full()?;
        if version > 2 {
            return Err(DAMAGED);
        }
        let sizes = cur.uint(2)? as usize;
        let (offset, length) = (sizes >> 12, sizes >> 8 & 15);
        let base = sizes >> 4 & 15;
        let index = if version == 0 { 0 } else { sizes & 15 };
        if [offset, length, base, index].iter().any(|n| ![0, 4, 8].contains(n)) {
            return Err(DAMAGED);
        }
        let wide = if version == 2 { 4 } else { 2 };
        let count = cur.uint(wide)?;
        let mut entries = Vec::new();
        for _ in 0..count {
            let before = cur.0;
            let id = cur.uint(wide)? as u32;
            let method = if version == 0 { 0 } else { cur.uint(2)? as u8 & 15 };
            let external = cur.uint(2)? != 0;
            let base = cur.uint(base)?;
            let mut extents = Vec::new();
            for _ in 0..cur.uint(2)? {
                cur.take(index)?;
                let start = cur.uint(offset)?.checked_add(base).ok_or(DAMAGED)?;
                let len = cur.uint(length)?;
                // A zero length means "to the end".
                let end = match len {
                    0 => u64::MAX,
                    _ => start.checked_add(len).ok_or(DAMAGED)?,
                };
                extents.push(start..end);
            }
            entries.push(Location {
                id,
                method,
                external,
                extents,
                raw: before[..before.len() - cur.0.len()].to_vec(),
            });
        }
        Ok(Self {
            head: body[..6].try_into().expect("six bytes"),
            entries,
        })
    }

    fn write(&self, kept: &HashSet<u32>) -> Vec<u8> {
        let entries: Vec<_> = self.entries.iter().filter(|e| kept.contains(&e.id)).collect();
        let mut out = self.head.to_vec();
        push_count(&mut out, entries.len(), self.head[0] == 2);
        for entry in entries {
            out.extend_from_slice(&entry.raw);
        }
        out
    }
}

fn push_count(out: &mut Vec<u8>, count: usize, wide: bool) {
    if wide {
        out.extend_from_slice(&(count as u32).to_be_bytes());
    } else {
        out.extend_from_slice(&(count as u16).to_be_bytes());
    }
}

struct Item {
    id: u32,
    kind: Kind4,
    /// Content type of a `mime` item.
    mime: String,
    /// The entry's box with its name blanked.
    raw: Vec<u8>,
}

fn parse_items(iinf: &[u8]) -> Result<Vec<Item>> {
    let head = if iinf.first() == Some(&0) { 6 } else { 8 };
    let mut items = Vec::new();
    for entry in children(iinf.get(head..).ok_or(DAMAGED)?, 0)? {
        let mut cur = Cur(entry.body);
        let (version, _) = cur.full()?;
        if &entry.kind != b"infe" || !(2..=3).contains(&version) {
            return Err(Error::Invalid("unsupported HEIC item list"));
        }
        let id = cur.uint(if version == 2 { 2 } else { 4 })? as u32;
        cur.take(2)?; // protection
        let kind = cur.kind()?;
        let name_len = cur.0.iter().position(|&b| b == 0).unwrap_or(cur.0.len());
        let mime = match &kind {
            b"mime" => cur.0.get(name_len + 1..).unwrap_or_default(),
            _ => &[],
        };
        let mut raw = entry.raw.to_vec();
        let name_start = raw.len() - cur.0.len();
        raw[name_start..name_start + name_len].fill(0);
        items.push(Item {
            id,
            kind,
            mime: text(mime.split(|&b| b == 0).next().unwrap_or_default()),
            raw,
        });
    }
    Ok(items)
}

struct Reference {
    kind: Kind4,
    from: u32,
    to: Vec<u32>,
}

fn parse_references(iref: &[u8]) -> Result<Vec<Reference>> {
    let wide = if Cur(iref).full()?.0 == 0 { 2 } else { 4 };
    children(&iref[4..], 0)?
        .iter()
        .map(|b| {
            let mut cur = Cur(b.body);
            let from = cur.uint(wide)? as u32;
            let count = cur.uint(2)?;
            let to = (0..count)
                .map(|_| Ok(cur.uint(wide)? as u32))
                .collect::<Result<_>>()?;
            Ok(Reference {
                kind: b.kind,
                from,
                to,
            })
        })
        .collect()
}

/// One item's property list: `ipco` positions (from 1) and whether a reader
/// must understand each.
type Properties = (u32, Vec<(u16, bool)>);

fn parse_associations(ipma: &[u8]) -> Result<Vec<Properties>> {
    let mut cur = Cur(ipma);
    let (version, flags) = cur.full()?;
    let mut items = Vec::new();
    for _ in 0..cur.uint(4)? {
        let id = cur.uint(if version == 0 { 2 } else { 4 })? as u32;
        let mut properties = Vec::new();
        for _ in 0..cur.uint(1)? {
            let (value, top) = if flags & 1 == 0 {
                (cur.uint(1)? as u16, 0x80)
            } else {
                (cur.uint(2)? as u16, 0x8000)
            };
            properties.push((value & (top - 1), value & top != 0));
        }
        items.push((id, properties));
    }
    Ok(items)
}

fn write_associations(ipma: &[u8], items: &[Properties]) -> Vec<u8> {
    let mut out = ipma[..4].to_vec();
    push_count(&mut out, items.len(), true);
    for (id, properties) in items {
        if ipma[0] == 0 {
            out.extend_from_slice(&(*id as u16).to_be_bytes());
        } else {
            out.extend_from_slice(&id.to_be_bytes());
        }
        out.push(properties.len() as u8);
        for &(index, essential) in properties {
            if ipma[3] & 1 == 0 {
                out.push(index as u8 | if essential { 0x80 } else { 0 });
            } else {
                let top = if essential { 0x8000 } else { 0 };
                out.extend_from_slice(&(index | top).to_be_bytes());
            }
        }
    }
    out
}

/// Item properties needed to decode and place a picture. Others, such as
/// user descriptions, alternative text and creation times, are dropped
/// unless the file marks them essential.
fn keep_property(kind: &Kind4) -> bool {
    matches!(
        kind,
        b"hvcC" | b"lhvC" | b"av1C" | b"avcC" | b"vvcC" | b"jpgC" | b"ispe" | b"pixi" | b"colr"
            | b"pasp" | b"clap" | b"irot" | b"imir" | b"iscl" | b"rloc" | b"auxC" | b"clli" | b"mdcv"
            | b"cclv" | b"amve" | b"ndwt" | b"reve" | b"lsel" | b"a1op" | b"a1lx" | b"tols" | b"oinf"
    )
}

/// The parts of a photo's index that decide what is kept.
struct Photo {
    items: Vec<Item>,
    primary: u32,
    references: Vec<Reference>,
    locations: Locations,
    properties: Vec<(Kind4, Vec<u8>)>,
    associations: Vec<Properties>,
}

impl Photo {
    fn parse(boxes: &[Child<'_>]) -> Result<Self> {
        let find = |kind: &Kind4| boxes.iter().find(|b| &b.kind == kind);
        let need = |kind: &Kind4| find(kind).ok_or(Error::Invalid("no photo found in this file"));
        let mut pitm = Cur(need(b"pitm")?.body);
        let wide = if pitm.full()?.0 == 0 { 2 } else { 4 };
        let mut properties = Vec::new();
        let mut associations = Vec::new();
        for part in children(need(b"iprp")?.body, 0)? {
            match &part.kind {
                b"ipco" => properties.extend(
                    children(part.body, 0)?
                        .iter()
                        .map(|p| (p.kind, p.body.to_vec())),
                ),
                b"ipma" => associations.extend(parse_associations(part.body)?),
                _ => {}
            }
        }
        Ok(Self {
            items: parse_items(need(b"iinf")?.body)?,
            primary: pitm.uint(wide)? as u32,
            references: match find(b"iref") {
                Some(iref) => parse_references(iref.body)?,
                None => Vec::new(),
            },
            locations: Locations::parse(need(b"iloc")?.body)?,
            properties,
            associations,
        })
    }

    /// What kind of extra picture an item is, from its `auxC` property.
    fn auxiliary_type(&self, id: u32) -> Option<String> {
        self.associations
            .iter()
            .filter(|(item, _)| *item == id)
            .flat_map(|(_, properties)| properties)
            .filter_map(|(index, _)| self.properties.get(usize::from(*index).checked_sub(1)?))
            .find(|(kind, _)| kind == b"auxC")
            .map(|(_, body)| {
                let urn = body.get(4..).unwrap_or_default();
                text(urn.split(|&b| b == 0).next().unwrap_or_default())
            })
    }

    /// The main picture and what it is built from: its tiles, transparency,
    /// and the HDR version made from it with that version's gain map.
    fn kept(&self) -> HashSet<u32> {
        let is_alpha = |id| {
            self.auxiliary_type(id).is_some_and(|urn| {
                urn == "urn:mpeg:hevc:2015:auxid:1" || urn.ends_with(":auxiliary:alpha")
            })
        };
        let hdr: HashSet<u32> = self
            .items
            .iter()
            .filter(|i| &i.kind == b"tmap")
            .map(|i| i.id)
            .collect();
        let mut kept = HashSet::from([self.primary]);
        loop {
            let before = kept.len();
            for r in &self.references {
                match &r.kind {
                    b"dimg" | b"base" | b"exbl" | b"pred" | b"iloc" => {
                        if kept.contains(&r.from) {
                            kept.extend(&r.to);
                        } else if hdr.contains(&r.from) && r.to.first() == Some(&self.primary) {
                            kept.insert(r.from);
                        }
                    }
                    b"auxl" if r.to.iter().any(|to| kept.contains(to)) && is_alpha(r.from) => {
                        kept.insert(r.from);
                    }
                    _ => {}
                }
            }
            if kept.len() == before {
                return kept;
            }
        }
    }

    /// Labels a dropped picture, or `None` for a part of another picture.
    fn label(&self, item: &Item) -> Option<&'static str> {
        let part = |r: &Reference| &r.kind == b"dimg" && r.to.contains(&item.id);
        if self.references.iter().any(part) {
            return None;
        }
        if let Some(urn) = self.auxiliary_type(item.id) {
            let urn = urn.to_ascii_lowercase();
            return Some(if urn.contains("gainmap") {
                "HDR gain map"
            } else if urn.contains("depth") || urn.contains("disparity") || urn.ends_with("auxid:2") {
                "Depth map"
            } else if urn.contains("matte") {
                "Portrait cut-out mask"
            } else {
                "Auxiliary picture"
            });
        }
        let is_thumbnail = |r: &Reference| &r.kind == b"thmb" && r.from == item.id;
        if self.references.iter().any(is_thumbnail) {
            return Some("Thumbnail");
        }
        Some("Additional picture")
    }
}

impl<R: Read + Seek> Scanner<'_, R> {
    fn heif(&mut self, tops: &[Top]) -> Result<()> {
        let index = tops
            .iter()
            .position(|t| &t.kind == b"meta")
            .ok_or(Error::Invalid("no photo found in this file"))?;
        let meta = tops[index];
        let is_kept = |i: usize, t: &Top| i == index || matches!(&t.kind, b"ftyp" | b"mdat");
        let kept_end = tops
            .iter()
            .enumerate()
            .filter(|(i, t)| is_kept(*i, t))
            .map(|(_, t)| t.end)
            .max()
            .unwrap_or(0);
        self.photo(&meta, tops)?;
        for (i, top) in tops.iter().enumerate() {
            if !is_kept(i, top) {
                self.drop_top(top, kept_end)?;
            }
        }
        // Whatever the kept items do not use goes, whether listed or not.
        self.discard.clear();
        self.discard.push(0..self.len);
        self.blank_discarded(tops);
        Ok(())
    }

    /// Rewrites the photo's index without the dropped items. The space saved
    /// becomes padding after it, so the picture data does not move.
    fn photo(&mut self, meta: &Top, tops: &[Top]) -> Result<()> {
        let body = self.read(meta.body(), MAX_INDEX)?;
        let version = body.get(..4).ok_or(DAMAGED)?;
        let base = meta.start + meta.header + 4;
        let boxes = children(&body[4..], base)?;
        let photo = Photo::parse(&boxes)?;
        let kept = photo.kept();
        let listed: HashSet<u32> = photo.items.iter().map(|item| item.id).collect();
        if !kept.is_subset(&listed) {
            return Err(DAMAGED);
        }
        let idat = boxes
            .iter()
            .find(|b| &b.kind == b"idat")
            .map_or(&[][..], |b| b.body);

        // Data of kept items, in the file and in the index itself.
        let mut kept_idat = vec![false; idat.len()];
        for location in photo.locations.entries.iter().filter(|l| kept.contains(&l.id)) {
            if location.external {
                return Err(Error::Invalid("this photo is stored in other files"));
            }
            for extent in &location.extents {
                match location.method {
                    0 => {
                        let range = extent.start..extent.end.min(self.len);
                        let inside = |t: &&Top| {
                            &t.kind == b"mdat"
                                && t.body().start <= range.start
                                && range.end <= t.end
                        };
                        if range.start > range.end || !tops.iter().any(|t| inside(&t)) {
                            return Err(DAMAGED);
                        }
                        self.keep.push(range);
                    }
                    1 => {
                        let end = extent.end.min(idat.len() as u64);
                        kept_idat
                            .get_mut(extent.start as usize..end as usize)
                            .ok_or(DAMAGED)?
                            .fill(true);
                    }
                    // Method 2 cuts items out of other items, which `kept`
                    // follows through their `iloc` references.
                    2 => {}
                    _ => return Err(DAMAGED),
                }
            }
        }

        for item in photo.items.iter().filter(|i| !kept.contains(&i.id)) {
            self.describe_item(item, &photo, idat)?;
        }

        let mut out = version.to_vec();
        for child in &boxes {
            let rebuilt = match &child.kind {
                b"pitm" | b"dinf" => child.raw.to_vec(),
                b"hdlr" => {
                    self.tag("handler name", &text(child.body.get(24..).unwrap_or_default()));
                    let mut body = child.body.to_vec();
                    body.get_mut(12..).ok_or(DAMAGED)?.fill(0);
                    make_box(&child.kind, &body)
                }
                b"iinf" => {
                    let items: Vec<_> =
                        photo.items.iter().filter(|i| kept.contains(&i.id)).collect();
                    let mut body = child.body[..4].to_vec();
                    push_count(&mut body, items.len(), child.body[0] != 0);
                    for item in items {
                        body.extend_from_slice(&item.raw);
                    }
                    make_box(&child.kind, &body)
                }
                b"iloc" => make_box(&child.kind, &photo.locations.write(&kept)),
                b"iref" => match rebuild_references(child.body, &photo.references, &kept) {
                    Some(body) => make_box(&child.kind, &body),
                    None => continue,
                },
                b"iprp" => make_box(&child.kind, &self.rebuild_properties(child.body, &photo, &kept)?),
                b"idat" => {
                    let body: Vec<u8> = child
                        .body
                        .iter()
                        .zip(&kept_idat)
                        .map(|(&b, &keep)| if keep { b } else { 0 })
                        .collect();
                    make_box(&child.kind, &body)
                }
                b"grpl" => match rebuild_groups(child.body, &kept)? {
                    Some(body) => make_box(&child.kind, &body),
                    None => continue,
                },
                _ => {
                    self.describe(&child.kind, child.body, 0);
                    continue;
                }
            };
            out.extend_from_slice(&rebuilt);
        }

        let mut new = make_box(b"meta", &out);
        let old_len = (meta.end - meta.start) as usize;
        match old_len.checked_sub(new.len()) {
            Some(0) => {}
            // Dropping anything frees at least a whole box.
            Some(spare @ 8..) => new.extend(make_box(b"free", &vec![0; spare - 8])),
            _ => return Err(Error::Invalid("unsupported HEIC layout")),
        }
        self.plan.patches.push((meta.start, new));
        Ok(())
    }

    fn describe_item(&mut self, item: &Item, photo: &Photo, idat: &[u8]) -> Result<()> {
        if !matches!(&item.kind, b"Exif" | b"mime" | b"uri ") {
            if let Some(label) = photo.label(item) {
                let entry = (label.to_string(), "Stored next to the main picture".to_string());
                if !self.found.blocks.contains(&entry) {
                    self.found.blocks.push(entry);
                }
            }
            return Ok(());
        }
        let mut data = Vec::new();
        for location in photo.locations.entries.iter().filter(|l| l.id == item.id) {
            for extent in &location.extents {
                let part = match location.method {
                    0 => self.read(extent.start..extent.end.min(self.len), MAX_DESCRIBED).ok(),
                    1 => idat
                        .get(extent.start as usize..extent.end.min(idat.len() as u64) as usize)
                        .map(<[u8]>::to_vec),
                    _ => None,
                };
                data.extend(part.unwrap_or_default());
            }
        }
        match &item.kind {
            // The data starts with the distance to the TIFF header.
            b"Exif" if self.found.exif.is_none() && data.len() > 4 => {
                let skip = Cur(&data).uint(4)? as usize;
                match data.get(4..).and_then(|d| d.get(skip..)) {
                    Some(tiff) => self.found.exif = Some(tiff.to_vec()),
                    None => self.found.block("Exif", data.len() as u64),
                }
            }
            b"mime" if item.mime == "application/rdf+xml" => self.found.xmp.push(data),
            _ => {
                let label = match item.mime.as_str() {
                    "" => format!("Embedded data ({})", printable(&item.kind)),
                    mime => format!("Embedded data ({mime})"),
                };
                self.found.block(label, data.len() as u64);
            }
        }
        Ok(())
    }

    /// Properties are referred to by position, so a dropped one leaves a
    /// `free` box in its place, and links to it become 0, "no property".
    fn rebuild_properties(
        &mut self,
        iprp: &[u8],
        photo: &Photo,
        kept: &HashSet<u32>,
    ) -> Result<Vec<u8>> {
        let essential: HashSet<u16> = photo
            .associations
            .iter()
            .filter(|(id, _)| kept.contains(id))
            .flat_map(|(_, properties)| properties)
            .filter(|(_, essential)| *essential)
            .map(|(index, _)| *index)
            .collect();
        let dropped: HashSet<u16> = photo
            .properties
            .iter()
            .zip(1u16..)
            .filter(|((kind, _), index)| !keep_property(kind) && !essential.contains(index))
            .map(|(_, index)| index)
            .collect();
        let mut out = Vec::new();
        for part in children(iprp, 0)? {
            match &part.kind {
                b"ipco" => {
                    let mut body = Vec::new();
                    for (property, index) in children(part.body, 0)?.iter().zip(1u16..) {
                        if dropped.contains(&index) {
                            self.describe_property(property);
                            body.extend(make_box(b"free", &vec![0; property.raw.len() - 8]));
                        } else {
                            body.extend_from_slice(property.raw);
                        }
                    }
                    out.extend(make_box(&part.kind, &body));
                }
                b"ipma" => {
                    let mut items = parse_associations(part.body)?;
                    items.retain(|(id, _)| kept.contains(id));
                    for (_, properties) in &mut items {
                        for property in properties.iter_mut() {
                            if dropped.contains(&property.0) {
                                *property = (0, false);
                            }
                        }
                    }
                    out.extend(make_box(&part.kind, &write_associations(part.body, &items)));
                }
                _ => self.describe(&part.kind, part.body, 0),
            }
        }
        Ok(out)
    }

    fn describe_property(&mut self, property: &Child<'_>) {
        let body = property.body;
        if body.iter().all(|&b| b == 0) {
            return;
        }
        let strings = || {
            let parts = body.get(4..).unwrap_or_default().split(|&b| b == 0);
            let parts: Vec<_> = parts.map(text).filter(|t| !t.is_empty()).collect();
            parts.join(", ")
        };
        match &property.kind {
            b"udes" | b"altt" => self.tag("description", &strings()),
            b"crtt" | b"mdft" => self.found.block("Picture date", body.len() as u64),
            kind => self.found.block(box_label(kind), body.len() as u64),
        }
    }
}

/// The reference table without dropped items, or `None` if nothing is left.
fn rebuild_references(iref: &[u8], all: &[Reference], kept: &HashSet<u32>) -> Option<Vec<u8>> {
    let wide = iref[0] != 0;
    let mut out = iref[..4].to_vec();
    for reference in all.iter().filter(|r| kept.contains(&r.from)) {
        let to: Vec<u32> = reference
            .to
            .iter()
            .copied()
            .filter(|id| kept.contains(id))
            .collect();
        if to.is_empty() {
            continue;
        }
        let mut body = Vec::new();
        push_count(&mut body, reference.from as usize, wide);
        push_count(&mut body, to.len(), false);
        for id in to {
            push_count(&mut body, id as usize, wide);
        }
        out.extend(make_box(&reference.kind, &body));
    }
    (out.len() > 4).then_some(out)
}

/// Groups whose members are all kept, or `None` if there are none.
fn rebuild_groups(grpl: &[u8], kept: &HashSet<u32>) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    for group in children(grpl, 0)? {
        let mut cur = Cur(group.body);
        cur.take(8)?;
        let mut whole = true;
        for _ in 0..cur.uint(4)? {
            whole &= kept.contains(&(cur.uint(4)? as u32));
        }
        if whole {
            out.extend_from_slice(group.raw);
        }
    }
    Ok((!out.is_empty()).then_some(out))
}
