use std::io::Cursor;

use exif::{Context, In, Reader, Tag};
use image::{DynamicImage, ImageFormat, imageops::FilterType};
use img_parts::{Bytes, jpeg::Jpeg, png::Png, riff::RiffContent, webp::WebP};

use super::{Error, MetadataSummary, Result};

pub fn inspect(input: &[u8]) -> Result<MetadataSummary> {
    let exif = match Reader::new().read_from_container(&mut Cursor::new(input)) {
        Ok(exif) => exif,
        Err(exif::Error::NotFound(_)) => return Ok(MetadataSummary::default()),
        Err(e) => return Err(e.into()),
    };
    let field = |tag| {
        exif.get_field(tag, In::PRIMARY)
            .map(|f| f.display_value().to_string())
    };
    Ok(MetadataSummary {
        gps: exif.fields().any(|f| f.tag.context() == Context::Gps),
        make: field(Tag::Make),
        model: field(Tag::Model),
        date_time: field(Tag::DateTimeOriginal).or_else(|| field(Tag::DateTime)),
        tag_count: exif.fields().count(),
    })
}

fn private_marker(marker: u8) -> bool {
    matches!(marker, 0xe1 | 0xed | 0xfe) // APP1 (Exif/XMP), APP13 (IPTC), comment
}

// img-parts preserves everything from the first scan through EOF as one blob.
// Walk the later scan boundaries to remove inter-scan metadata and any trailer.
fn clean_scans(bytes: &[u8], mut pos: usize, output: &mut Vec<u8>) -> Result<()> {
    let invalid = Error::Invalid("truncated JPEG scan");
    let mut start = pos;
    while let Some(offset) = bytes[pos..].iter().position(|&b| b == 0xff) {
        let marker_start = pos + offset;
        pos = marker_start + 1;
        while bytes.get(pos) == Some(&0xff) {
            pos += 1;
        }
        let Some(&marker) = bytes.get(pos) else { break };
        pos += 1;
        match marker {
            0x00 | 0x01 | 0xd0..=0xd7 => continue, // stuffed byte or standalone marker
            0xd9 => {
                output.extend_from_slice(&bytes[start..pos]);
                return Ok(());
            }
            _ => {
                let Some(&[hi, lo]) = bytes.get(pos..pos + 2) else {
                    break;
                };
                let len = usize::from(u16::from_be_bytes([hi, lo]));
                if len < 2 || len > bytes.len() - pos {
                    break;
                }
                pos += len;
                if private_marker(marker) {
                    output.extend_from_slice(&bytes[start..marker_start]);
                    start = pos;
                }
            }
        }
    }
    Err(invalid)
}

pub fn strip(input: Vec<u8>, format: ImageFormat) -> Result<Vec<u8>> {
    let bytes = Bytes::from(input);
    match format {
        ImageFormat::Jpeg => {
            let mut jpeg = Jpeg::from_bytes(bytes)?;
            if jpeg.dimensions().is_none() || jpeg.segment_by_marker(0xda).is_none() {
                return Err(Error::Invalid("missing JPEG frame or scan"));
            }
            if jpeg
                .segments()
                .iter()
                .any(|s| s.marker() == 0xe2 && s.contents().starts_with(b"MPF\0"))
            {
                return Err(Error::Invalid("multi-picture JPEG is unsupported"));
            }
            jpeg.segments_mut().retain(|s| !private_marker(s.marker()));
            let scan = 2 + jpeg.segments().iter().map(|s| s.len()).sum::<usize>();
            let encoded = jpeg.encoder().bytes();
            let mut output = encoded[..scan].to_vec();
            clean_scans(&encoded, scan, &mut output)?;
            Ok(output)
        }
        ImageFormat::Png => {
            let mut png = Png::from_bytes(bytes)?;
            if png.dimensions().is_none()
                || png.chunk_by_type(*b"IDAT").is_none()
                || png.chunk_by_type(*b"IEND").is_none()
            {
                return Err(Error::Invalid("incomplete PNG"));
            }
            png.chunks_mut().retain(|c| {
                !matches!(
                    &c.kind(),
                    b"eXIf" | b"iTXt" | b"tEXt" | b"zTXt" | b"tIME" | b"iPTC"
                )
            });
            Ok(png.encoder().bytes().to_vec())
        }
        ImageFormat::WebP => {
            let mut webp = WebP::from_bytes(bytes)?;
            if webp.dimensions().is_none()
                || ![*b"VP8 ", *b"VP8L", *b"ANMF"]
                    .iter()
                    .any(|&id| webp.has_chunk(id))
            {
                return Err(Error::Invalid("incomplete WebP"));
            }
            webp.chunks_mut()
                .retain(|c| !matches!(&c.id(), b"EXIF" | b"XMP " | b"IPTC"));
            for chunk in webp.chunks_mut().iter_mut().filter(|c| c.id() == *b"VP8X") {
                let RiffContent::Data(data) = chunk.content_mut() else {
                    return Err(Error::Invalid("invalid VP8X header"));
                };
                if data.len() != 10 {
                    return Err(Error::Invalid("invalid VP8X header"));
                }
                let mut header = data.to_vec();
                header[0] &= !0x0c; // EXIF and XMP presence bits
                *data = header.into();
            }
            Ok(webp.encoder().bytes().to_vec())
        }
        _ => Err(Error::Invalid("supported images are JPEG, PNG and WebP")),
    }
}

pub fn convert(input: &[u8], format: ImageFormat, limit: Option<u32>) -> Result<Vec<u8>> {
    let mut image = image::load_from_memory(input)?;
    if let Some(limit) = limit {
        if limit == 0 {
            return Err(Error::Invalid("maximum dimension must be positive"));
        }
        if image.width().max(image.height()) > limit {
            image = image.resize(limit, limit, FilterType::Lanczos3);
        }
    }
    if format == ImageFormat::Jpeg {
        image = DynamicImage::ImageRgb8(image.into_rgb8());
    }
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, format)?;
    Ok(output.into_inner())
}
