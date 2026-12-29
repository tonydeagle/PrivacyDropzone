//! A readable listing of the metadata a file carries, for the details view.
//! Everything listed here is removed by cleaning, except where a section
//! says otherwise.

use std::{collections::BTreeSet, io::Cursor};

use exif::{Context, Exif, In, Reader, Tag, Value};
use image::ImageFormat;
use img_parts::{jpeg::Jpeg, png::Png, riff::RiffContent, webp::WebP};
use lopdf::{Dictionary, Document, Object};

use super::{
    MetadataSummary, Result,
    image_clean::{JFIF_HEADER_LEN, clean_scans, keep_jpeg_segment, keep_png_chunk, keep_webp_chunk},
    isobmff::{self, Kind, Scan},
    pdf_clean,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    pub sections: Vec<Section>,
    /// Facts about the file that cleaning keeps or cannot change.
    pub notes: Vec<String>,
}

impl Details {
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    fn push(&mut self, title: &'static str, fields: Vec<Field>) {
        if !fields.is_empty() {
            self.sections.push(Section { title, fields });
        }
    }
}

fn field(label: impl Into<String>, value: impl Into<String>) -> Field {
    Field {
        label: label.into(),
        value: value.into(),
    }
}

/// Longest value shown in full; longer ones are cut with an ellipsis.
const MAX_VALUE_CHARS: usize = 160;
/// Most XMP properties listed, so a huge packet stays readable.
const MAX_XMP_FIELDS: usize = 40;

fn shorten(value: &str) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.chars().count() <= MAX_VALUE_CHARS {
        value
    } else {
        let cut: String = value.chars().take(MAX_VALUE_CHARS).collect();
        format!("{cut}…")
    }
}

fn size(bytes: usize) -> String {
    isobmff::size(bytes as u64)
}

/// "DateTimeOriginal" → "Date Time Original", "GPSAltitude" → "GPS Altitude".
fn words(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1);
        let boundary = c.is_uppercase()
            && prev.is_some_and(|p| {
                p.is_lowercase() || (p.is_uppercase() && next.is_some_and(|n| n.is_lowercase()))
            });
        if boundary || (c.is_ascii_digit() && prev.is_some_and(|p| p.is_alphabetic())) {
            out.push(' ');
        }
        out.push(c);
    }
    out
}

// ---------------------------------------------------------------- images ---

pub fn image(input: &[u8], format: ImageFormat) -> Details {
    let mut details = Details::default();
    if let Ok(exif) = Reader::new().read_from_container(&mut Cursor::new(input)) {
        exif_sections(&exif, &mut details);
    }
    let other = match format {
        ImageFormat::Jpeg => jpeg_blocks(input),
        ImageFormat::Png => png_blocks(input, &mut details),
        ImageFormat::WebP => webp_blocks(input),
        _ => Vec::new(),
    };
    merge(&mut details, OTHER, other);
    details
}

fn exif_value(exif: &Exif, f: &exif::Field) -> String {
    if f.tag == Tag::MakerNote
        && let Value::Undefined(bytes, _) = &f.value
    {
        return format!("Manufacturer data, {}", size(bytes.len()));
    }
    let text = f.display_value().with_unit(exif).to_string();
    shorten(text.trim_matches('"'))
}

/// Plain names for the tags people care about; others are spelled out from
/// their Exif names.
fn exif_label(tag: Tag) -> String {
    let label = match tag {
        Tag::DateTimeOriginal => "Taken",
        Tag::DateTimeDigitized => "Digitized",
        Tag::DateTime => "Last changed",
        Tag::GPSAltitude => "Altitude",
        Tag::GPSDateStamp => "GPS date",
        Tag::GPSTimeStamp => "GPS time (UTC)",
        Tag::GPSImgDirection => "Facing direction",
        Tag::GPSSpeed => "Speed",
        Tag::LensModel => "Lens",
        Tag::LensMake => "Lens make",
        Tag::BodySerialNumber => "Camera serial number",
        Tag::LensSerialNumber => "Lens serial number",
        Tag::CameraOwnerName => "Camera owner",
        Tag::ImageUniqueID => "Unique image ID",
        Tag::ImageDescription => "Description",
        Tag::UserComment => "Comment",
        Tag::MakerNote => "Maker notes",
        Tag::ExposureTime => "Exposure time",
        Tag::FNumber => "Aperture",
        Tag::PhotographicSensitivity => "ISO",
        Tag::FocalLength => "Focal length",
        _ => return words(&tag.to_string()),
    };
    label.to_string()
}

/// The time zone tag that belongs to a date tag.
fn offset_for(tag: Tag) -> Option<Tag> {
    match tag {
        Tag::DateTime => Some(Tag::OffsetTime),
        Tag::DateTimeOriginal => Some(Tag::OffsetTimeOriginal),
        Tag::DateTimeDigitized => Some(Tag::OffsetTimeDigitized),
        _ => None,
    }
}

fn gps_coordinate(exif: &Exif, value: Tag, reference: Tag) -> Option<f64> {
    let field = exif.get_field(value, In::PRIMARY)?;
    let Value::Rational(parts) = &field.value else {
        return None;
    };
    let mut degrees = 0.0;
    for (part, scale) in parts.iter().zip([1.0, 60.0, 3600.0]) {
        degrees += part.to_f64() / scale;
    }
    let negative = exif
        .get_field(reference, In::PRIMARY)
        .map(|r| r.display_value().to_string())
        .is_some_and(|r| r.contains('S') || r.contains('W'));
    Some(if negative { -degrees } else { degrees })
}

fn coordinates(lat: f64, lon: f64) -> String {
    let ns = if lat < 0.0 { 'S' } else { 'N' };
    let ew = if lon < 0.0 { 'W' } else { 'E' };
    format!("{:.5}° {ns}, {:.5}° {ew}", lat.abs(), lon.abs())
}

fn exif_sections(exif: &Exif, details: &mut Details) {
    let mut location = Vec::new();
    let mut dates = Vec::new();
    let mut camera = Vec::new();
    let mut people = Vec::new();
    let mut settings = Vec::new();
    let mut thumbnail = false;

    if let (Some(lat), Some(lon)) = (
        gps_coordinate(exif, Tag::GPSLatitude, Tag::GPSLatitudeRef),
        gps_coordinate(exif, Tag::GPSLongitude, Tag::GPSLongitudeRef),
    ) {
        location.push(field("Coordinates", coordinates(lat, lon)));
    }

    for f in exif.fields() {
        if f.ifd_num == In::THUMBNAIL {
            thumbnail = true;
            continue;
        }
        // Kept by cleaning so the photo displays upright.
        if f.tag == Tag::Orientation {
            continue;
        }
        let tag = f.tag;
        let entry = || field(exif_label(tag), exif_value(exif, f));
        // Shown with the matching date, or with the altitude, instead.
        let folded = |date: Tag| exif.get_field(date, In::PRIMARY).is_some();
        match tag {
            Tag::GPSLatitude | Tag::GPSLatitudeRef | Tag::GPSLongitude | Tag::GPSLongitudeRef
                if !location.is_empty() => {}
            Tag::GPSVersionID => {}
            Tag::GPSAltitudeRef if folded(Tag::GPSAltitude) => {}
            Tag::OffsetTime if folded(Tag::DateTime) => {}
            Tag::OffsetTimeOriginal if folded(Tag::DateTimeOriginal) => {}
            Tag::OffsetTimeDigitized if folded(Tag::DateTimeDigitized) => {}
            Tag::DateTime | Tag::DateTimeOriginal | Tag::DateTimeDigitized => {
                let mut value = exif_value(exif, f);
                if let Some(offset) = offset_for(tag).and_then(|o| exif.get_field(o, In::PRIMARY)) {
                    value = format!("{value} {}", exif_value(exif, offset));
                }
                dates.push(field(exif_label(tag), value));
            }
            _ if tag.context() == Context::Gps => location.push(entry()),
            Tag::OffsetTime
            | Tag::OffsetTimeOriginal
            | Tag::OffsetTimeDigitized
            | Tag::SubSecTime
            | Tag::SubSecTimeOriginal
            | Tag::SubSecTimeDigitized => dates.push(entry()),
            Tag::Make
            | Tag::Model
            | Tag::LensMake
            | Tag::LensModel
            | Tag::LensSpecification
            | Tag::BodySerialNumber
            | Tag::LensSerialNumber
            | Tag::Software
            | Tag::MakerNote => camera.push(entry()),
            Tag::Artist
            | Tag::Copyright
            | Tag::ImageDescription
            | Tag::UserComment
            | Tag::CameraOwnerName
            | Tag::ImageUniqueID => people.push(entry()),
            _ if tag.context() == Context::Interop => {}
            _ => settings.push(entry()),
        }
    }

    details.push("Location", location);
    details.push("Date & Time", dates);
    details.push("Camera & Software", camera);
    details.push("Description & Ownership", people);
    details.push("Camera Settings", settings);
    if thumbnail {
        let note = "A small copy of the photo, which may show it before editing";
        merge(details, OTHER, vec![field("Exif thumbnail", note)]);
    }
    if exif
        .get_field(Tag::Orientation, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .is_some_and(|v| (2..=8).contains(&v))
    {
        details
            .notes
            .push("The rotation tag is kept so the photo stays upright.".to_string());
    }
}

const OTHER: &str = "Other Embedded Data";

/// Merges `fields` into an existing section of that title, or adds one.
fn merge(details: &mut Details, title: &'static str, fields: Vec<Field>) {
    match details.sections.iter_mut().find(|s| s.title == title) {
        Some(section) => section.fields.extend(fields),
        None => details.push(title, fields),
    }
}

const XMP_ID: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const XMP_EXTENSION_ID: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";

fn jpeg_blocks(input: &[u8]) -> Vec<Field> {
    let Ok(jpeg) = Jpeg::from_bytes(input.to_vec().into()) else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    let mut extended_xmp = 0usize;
    for segment in jpeg.segments() {
        let (marker, contents) = (segment.marker(), segment.contents());
        if marker == 0xe0 && contents.starts_with(b"JFIF\0") && contents.len() > JFIF_HEADER_LEN {
            blocks.push(field("JFIF thumbnail", size(contents.len() - JFIF_HEADER_LEN)));
        }
        if keep_jpeg_segment(marker, contents) || contents.starts_with(b"Exif\0\0") {
            continue;
        }
        let label = match marker {
            0xe1 if contents.starts_with(XMP_ID) => {
                blocks.push(field("XMP metadata", size(contents.len())));
                blocks.extend(xmp_fields(&contents[XMP_ID.len()..]));
                continue;
            }
            0xe1 if contents.starts_with(XMP_EXTENSION_ID) => {
                extended_xmp += contents.len();
                continue;
            }
            0xe2 if contents.starts_with(b"MPF\0") => "Multi-picture index".to_string(),
            0xeb => "Content credentials (C2PA)".to_string(),
            0xed if contents.starts_with(b"Photoshop 3.0\0") => {
                "Photoshop and IPTC data".to_string()
            }
            0xfe => {
                let text = String::from_utf8_lossy(contents);
                blocks.push(field("Comment", shorten(&text)));
                continue;
            }
            m => format!("APP{} data", m - 0xe0),
        };
        blocks.push(field(label, size(contents.len())));
    }
    if extended_xmp > 0 {
        blocks.push(field("Extended XMP data", size(extended_xmp)));
    }
    // Anything after the primary image: HDR gain maps, other pictures,
    // trailers.
    let scan = 2 + jpeg.segments().iter().map(|s| s.len()).sum::<usize>();
    let encoded = jpeg.encoder().bytes();
    let mut kept = Vec::new();
    if let Ok(end) = clean_scans(&encoded, scan, &mut kept)
        && end < encoded.len()
    {
        let rest = &encoded[end..];
        let label = if rest.starts_with(b"\xff\xd8\xff") {
            "Extra images (such as an HDR gain map)"
        } else {
            "Data after the image"
        };
        blocks.push(field(label, size(rest.len())));
    }
    blocks
}

fn png_text(kind: &[u8; 4], data: &[u8]) -> Option<Field> {
    let (keyword, rest) = data.split_at(data.iter().position(|&b| b == 0)?);
    let keyword = String::from_utf8_lossy(keyword).into_owned();
    let rest = &rest[1..];
    let text = match kind {
        b"tEXt" => rest.iter().map(|&b| char::from(b)).collect::<String>(),
        b"iTXt" => {
            let (&compressed, rest) = rest.split_first()?;
            let rest = rest.get(1..)?; // compression method
            let mut parts = rest.splitn(3, |&b| b == 0); // language, translated keyword
            let text = parts.nth(2)?;
            if compressed != 0 {
                format!("Compressed text, {}", size(text.len()))
            } else {
                String::from_utf8_lossy(text).into_owned()
            }
        }
        _ => format!("Compressed text, {}", size(rest.len())),
    };
    Some(field(keyword, shorten(&text)))
}

fn png_blocks(input: &[u8], details: &mut Details) -> Vec<Field> {
    let Ok(png) = Png::from_bytes(input.to_vec().into()) else {
        return Vec::new();
    };
    let mut text = Vec::new();
    let mut blocks = Vec::new();
    for chunk in png.chunks() {
        let kind = chunk.kind();
        if keep_png_chunk(&kind) {
            continue;
        }
        let data = chunk.contents();
        match &kind {
            b"eXIf" => {}
            b"iTXt" if data.starts_with(b"XML:com.adobe.xmp\0") => {
                blocks.push(field("XMP metadata", size(data.len())));
                if let Some(xml) = data
                    .splitn(6, |&b| b == 0)
                    .nth(5)
                    .filter(|_| data.get(18) == Some(&0))
                {
                    blocks.extend(xmp_fields(xml));
                }
            }
            b"tEXt" | b"zTXt" | b"iTXt" => text.extend(png_text(&kind, data)),
            b"tIME" if data.len() == 7 => {
                let year = u16::from_be_bytes([data[0], data[1]]);
                blocks.push(field(
                    "Last modified",
                    format!(
                        "{year}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                        data[2], data[3], data[4], data[5], data[6]
                    ),
                ));
            }
            b"caBX" => blocks.push(field("Content credentials (C2PA)", size(data.len()))),
            _ => blocks.push(field(
                format!("{} chunk", String::from_utf8_lossy(&kind)),
                size(data.len()),
            )),
        }
    }
    merge(details, "Text Fields", text);
    blocks
}

fn webp_blocks(input: &[u8]) -> Vec<Field> {
    let Ok(webp) = WebP::from_bytes(input.to_vec().into()) else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    for chunk in webp.chunks() {
        let id = chunk.id();
        if keep_webp_chunk(&id) || &id == b"EXIF" {
            continue;
        }
        let RiffContent::Data(data) = chunk.content() else {
            continue;
        };
        match &id {
            b"XMP " => {
                blocks.push(field("XMP metadata", size(data.len())));
                blocks.extend(xmp_fields(data));
            }
            b"C2PA" => blocks.push(field("Content credentials (C2PA)", size(data.len()))),
            _ => blocks.push(field(
                format!("{} chunk", String::from_utf8_lossy(&id).trim_end()),
                size(data.len()),
            )),
        }
    }
    blocks
}

/// Readable properties of an XMP packet: attributes and simple child
/// elements of each `rdf:Description`.
fn xmp_fields(xml: &[u8]) -> Vec<Field> {
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    let Ok(text) = std::str::from_utf8(xml) else {
        return Vec::new();
    };
    let text = text.trim_end_matches(['\0', ' ', '\n', '\r', '\t']);
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return Vec::new();
    };
    let mut fields = Vec::new();
    let descriptions = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Description" && n.tag_name().namespace() == Some(RDF));
    for description in descriptions {
        for attr in description.attributes() {
            if attr.namespace().is_none_or(|ns| ns == RDF) {
                continue;
            }
            fields.push(field(words(attr.name()), shorten(attr.value())));
        }
        for child in description.children().filter(|n| n.is_element()) {
            let value: Vec<&str> = child
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect();
            if !value.is_empty() {
                fields.push(field(words(child.tag_name().name()), shorten(&value.join(", "))));
            }
        }
    }
    if fields.len() > MAX_XMP_FIELDS {
        let more = fields.len() - MAX_XMP_FIELDS;
        fields.truncate(MAX_XMP_FIELDS);
        fields.push(field("More XMP properties", more.to_string()));
    }
    fields
}

// ------------------------------------------------- HEIC photos and videos ---

/// "+37.3349-122.0090+010.500/" → latitude, longitude and altitude.
fn iso6709(text: &str) -> Option<(f64, f64, Option<f64>)> {
    let mut parts: Vec<String> = Vec::new();
    for c in text.chars() {
        match c {
            '+' | '-' => parts.push(c.to_string()),
            '0'..='9' | '.' => parts.last_mut()?.push(c),
            _ => break,
        }
    }
    // More whole digits would mean degrees and minutes run together.
    let degrees = |part: &String, digits: usize| {
        let whole = part[1..].split('.').next()?.len();
        (whole <= digits).then(|| part.parse::<f64>().ok())?
    };
    let altitude = parts.get(2).and_then(|p| p.parse().ok());
    Some((degrees(parts.first()?, 2)?, degrees(parts.get(1)?, 3)?, altitude))
}

/// Seconds since 1904 as a UTC date and time.
fn date_1904(seconds: u64) -> String {
    let (days, time) = (seconds / 86400, seconds % 86400);
    // Civil date from a day count, with years starting in March so the leap
    // day comes last. 1904-01-01 is day 695361 after 0000-03-01.
    let days = days + 695_361;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

fn is_location(key: &str) -> bool {
    key.starts_with("location")
}

/// Everything cleaning removes from a HEIC photo or a video.
pub fn media(scan: &Scan) -> Details {
    let found = &scan.found;
    let mut details = Details::default();
    if let Some(tiff) = &found.exif {
        match Reader::new().read_raw(tiff.clone()) {
            Ok(exif) => exif_sections(&exif, &mut details),
            Err(_) => details.push(OTHER, vec![field("Exif", size(tiff.len()))]),
        }
        // The picture carries its own rotation, so this tag goes as well.
        details.notes.clear();
    }

    let mut location = Vec::new();
    let mut dates = Vec::new();
    let mut camera = Vec::new();
    let mut people = Vec::new();
    for (key, value) in &found.tags {
        let entry = |label: &str| field(label, shorten(value));
        match key.as_str() {
            "location.ISO6709" => match iso6709(value) {
                Some((lat, lon, altitude)) => {
                    location.push(field("Coordinates", coordinates(lat, lon)));
                    if let Some(altitude) = altitude {
                        location.push(field("Altitude", format!("{altitude} m")));
                    }
                }
                None => location.push(entry("Coordinates")),
            },
            "creationdate" => dates.push(entry("Taken")),
            "make" | "manufacturer" => camera.push(entry("Make")),
            "model" => camera.push(entry("Model")),
            "software" => camera.push(entry("Software")),
            "encoder" => camera.push(entry("Encoder")),
            "track name" | "handler name" => camera.push(entry("Track name")),
            "content.identifier" => people.push(entry("Live Photo ID")),
            "title" | "author" | "artist" | "comment" | "copyright" | "description" => {
                people.push(entry(&capitalized(key)));
            }
            key if is_location(key) => location.push(entry(&capitalized(key))),
            key => camera.push(entry(&capitalized(key))),
        }
    }
    for (label, seconds) in &found.dates {
        dates.push(field(*label, date_1904(*seconds)));
    }
    merge(&mut details, "Location", location);
    merge(&mut details, "Date & Time", dates);
    merge(&mut details, "Camera & Software", camera);
    merge(&mut details, "Description & Ownership", people);
    let mut other = Vec::new();
    let mut xmp = Vec::new();
    for packet in &found.xmp {
        other.push(field("XMP metadata", size(packet.len())));
        xmp.extend(xmp_fields(packet));
    }
    merge(&mut details, "XMP Metadata", xmp);
    other.extend(found.blocks.iter().map(|(l, v)| field(l, shorten(v))));
    merge(&mut details, OTHER, other);
    if scan.kind == Kind::Heif && found.blocks.iter().any(|(l, _)| l == "HDR gain map") {
        details
            .notes
            .push("The cleaned photo may look less bright on HDR screens.".to_string());
    }
    details
}

/// "content.identifier" → "Content identifier".
fn capitalized(key: &str) -> String {
    let text = words(&key.replace(['.', '_', '-'], " "));
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Unnamed value".to_string(),
    }
}

/// Counts and headline values of what cleaning removes.
pub fn media_summary(scan: &Scan) -> MetadataSummary {
    let details = media(scan);
    let value = |title: &str, labels: &[&str]| {
        let section = details.sections.iter().find(|s| s.title == title)?;
        let named = |label: &&str| section.fields.iter().find(|f| f.label == *label);
        labels.iter().find_map(named).map(|f| f.value.clone())
    };
    MetadataSummary {
        gps: scan.found.gps_track || details.sections.iter().any(|s| s.title == "Location"),
        make: value("Camera & Software", &["Make"]),
        model: value("Camera & Software", &["Model"]),
        date_time: value("Date & Time", &["Taken", "Last changed", "Recorded"]),
        tag_count: details.sections.iter().map(|s| s.fields.len()).sum(),
    }
}

// ------------------------------------------------------------------ PDFs ---

/// Decodes a PDF text string: UTF-16BE or UTF-8 with a byte order mark,
/// otherwise PDFDocEncoding, which matches Latin-1 for printable text.
fn pdf_text(bytes: &[u8]) -> String {
    if let Some(utf16) = bytes.strip_prefix(&[0xfe, 0xff]) {
        let units: Vec<u16> = utf16
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(utf8) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(utf8).into_owned()
    } else {
        bytes.iter().map(|&b| char::from(b)).collect()
    }
}

/// "D:20240305142233+01'00'" → "2024-03-05 14:22:33 +01:00".
fn pdf_date(text: &str) -> Option<String> {
    let digits = text.strip_prefix("D:").unwrap_or(text);
    let part = |range: std::ops::Range<usize>| digits.get(range).filter(|p| p.bytes().all(|b| b.is_ascii_digit()));
    let year = part(0..4)?;
    let mut out = year.to_string();
    for (range, sep) in [(4..6, '-'), (6..8, '-'), (8..10, ' '), (10..12, ':'), (12..14, ':')] {
        let Some(p) = part(range) else { break };
        out.push(sep);
        out.push_str(p);
    }
    let zone = digits.get(14..).unwrap_or("");
    if zone.starts_with('Z') {
        out.push_str(" UTC");
    } else if let Some(sign) = zone.chars().next().filter(|c| *c == '+' || *c == '-') {
        let nums: String = zone[1..].chars().filter(char::is_ascii_digit).collect();
        if nums.len() >= 2 {
            let minutes = nums.get(2..4).unwrap_or("00");
            out.push_str(&format!(" {sign}{}:{minutes}", &nums[..2]));
        }
    }
    Some(out)
}

fn pdf_info_label(key: &[u8]) -> String {
    match key {
        b"Creator" => "Created with".to_string(),
        b"Producer" => "PDF producer".to_string(),
        b"CreationDate" => "Created".to_string(),
        b"ModDate" => "Modified".to_string(),
        other => words(&String::from_utf8_lossy(other)),
    }
}

fn info_fields(doc: &Document, info: &Dictionary) -> Vec<Field> {
    info.iter()
        .filter_map(|(key, value)| {
            let value = doc.dereference(value).ok()?.1;
            let text = match value {
                Object::String(bytes, _) => pdf_text(bytes),
                Object::Name(name) => String::from_utf8_lossy(name).into_owned(),
                Object::Boolean(b) => b.to_string(),
                Object::Integer(i) => i.to_string(),
                _ => return None,
            };
            let text = match key.as_slice() {
                b"CreationDate" | b"ModDate" => pdf_date(&text).unwrap_or(text),
                _ => text,
            };
            let text = shorten(&text);
            (!text.is_empty()).then(|| field(pdf_info_label(key), text))
        })
        .collect()
}

/// Who commented on or marked up a PDF, and when.
fn annotation_fields(doc: &Document) -> Vec<Field> {
    let mut found = BTreeSet::new();
    let mut check = |dict: &Dictionary| {
        if !pdf_clean::is_annotation(dict) {
            return;
        }
        let text = |key: &[u8]| {
            let (_, value) = doc.dereference(dict.get(key).ok()?).ok()?;
            Some(pdf_text(value.as_str().ok()?)).filter(|t| !t.is_empty())
        };
        if pdf_clean::title_is_author(dict) {
            found.extend(text(b"T").map(|name| ("Author", shorten(&name))));
        }
        for key in [&b"CreationDate"[..], b"M"] {
            found.extend(text(key).map(|date| ("Date", pdf_date(&date).unwrap_or(date))));
        }
    };
    for object in doc.objects.values() {
        let Ok(dict) = object.as_dict() else { continue };
        check(dict);
        // Annotations may also be written directly in the page's list.
        if let Ok(list) = dict.get(b"Annots").and_then(Object::as_array) {
            list.iter().filter_map(|o| o.as_dict().ok()).for_each(&mut check);
        }
    }
    found.into_iter().map(|(l, v)| field(l, v)).collect()
}

/// What the photos inside a PDF carry, one field for each photo with metadata.
fn photo_fields(doc: &Document) -> Vec<Field> {
    doc.objects
        .values()
        .filter_map(|o| pdf_clean::embedded_jpeg(doc, o.as_stream().ok()?).ok()?)
        .filter_map(|jpeg| {
            let details = image(&jpeg, ImageFormat::Jpeg);
            let titles: Vec<_> = details.sections.iter().map(|s| s.title).collect();
            (!titles.is_empty()).then(|| titles.join(", "))
        })
        .enumerate()
        .map(|(i, titles)| field(format!("Photo {}", i + 1), titles))
        .collect()
}

pub fn pdf(input: &[u8]) -> Result<Details> {
    let doc = Document::load_mem(input)?;
    let mut details = Details::default();
    if doc.was_encrypted() || doc.is_encrypted() {
        details
            .notes
            .push("This PDF is encrypted, so it cannot be cleaned.".to_string());
    }

    if let Ok(info) = doc
        .trailer
        .get(b"Info")
        .and_then(|o| doc.dereference(o))
        .and_then(|(_, o)| o.as_dict())
    {
        details.push("Document Information", info_fields(&doc, info));
    }

    let mut xmp = Vec::new();
    let mut other = Vec::new();
    let streams = doc.objects.values().filter_map(|o| o.as_stream().ok());
    for stream in streams.filter(|s| s.dict.get(b"Type").and_then(Object::as_name).ok() == Some(b"Metadata")) {
        let content = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        other.push(field("XMP metadata", size(content.len())));
        xmp.extend(xmp_fields(&content));
    }
    details.push("XMP Metadata", xmp);
    if !doc.is_encrypted() {
        details.push("Comments & Markup", annotation_fields(&doc));
        details.push("Photos Inside", photo_fields(&doc));
    }

    if let Ok(Object::Array(ids)) = doc.trailer.get(b"ID")
        && let Some(Object::String(id, _)) = ids.first()
    {
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        other.push(field("Document ID", shorten(&hex)));
    }
    let piece_info = doc.objects.values().any(|o| match o {
        Object::Dictionary(d) => d.has(b"PieceInfo"),
        Object::Stream(s) => s.dict.has(b"PieceInfo"),
        _ => false,
    });
    if piece_info {
        other.push(field(
            "Application private data",
            "Editing data saved by apps such as Illustrator",
        ));
    }
    details.push(OTHER, other);
    Ok(details)
}
