use std::io::Cursor;

use exif::{Context, Field, In, Reader, Tag, Value, experimental::Writer};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, imageops::FilterType};
use img_parts::{
    Bytes, ImageEXIF,
    jpeg::{Jpeg, JpegSegment},
    png::Png,
    riff::RiffContent,
    webp::WebP,
};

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
        // Orientation is kept by `strip` so photos stay upright; it says
        // nothing about the photographer, so it is not counted as metadata.
        tag_count: exif.fields().filter(|f| f.tag != Tag::Orientation).count(),
    })
}

/// The Exif orientation (2-8) of a photo that viewers must rotate or flip to
/// display upright, or `None` when it displays as stored.
fn orientation(input: &[u8]) -> Option<u16> {
    let exif = Reader::new()
        .read_from_container(&mut Cursor::new(input))
        .ok()?;
    let value = exif
        .get_field(Tag::Orientation, In::PRIMARY)?
        .value
        .get_uint(0)?;
    u16::try_from(value).ok().filter(|v| (2..=8).contains(v))
}

/// A minimal Exif block holding only the orientation tag.
fn orientation_exif(orientation: u16) -> Result<Bytes> {
    let field = Field {
        tag: Tag::Orientation,
        ifd_num: In::PRIMARY,
        value: Value::Short(vec![orientation]),
    };
    let mut writer = Writer::new();
    writer.push_field(&field);
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, false)?;
    Ok(tiff.into_inner().into())
}

/// Application segments (APP0-APP15) and comments carry metadata such as
/// Exif, XMP, IPTC, C2PA/JUMBF and vendor data. Everything else is image data.
pub(super) fn metadata_marker(marker: u8) -> bool {
    matches!(marker, 0xe0..=0xef | 0xfe)
}

/// Allowlist of header metadata segments needed to display the image
/// correctly: the JFIF header, ICC colour profiles and the Adobe colour
/// transform. Any other application segment or comment is dropped.
pub(super) fn keep_jpeg_segment(marker: u8, contents: &[u8]) -> bool {
    match marker {
        0xe0 => contents.starts_with(b"JFIF\0"),
        0xe2 => contents.starts_with(b"ICC_PROFILE\0"),
        0xee => contents.starts_with(b"Adobe"),
        _ => !metadata_marker(marker),
    }
}

/// JFIF header without its optional embedded thumbnail, which may show the
/// picture as it was before cropping or editing.
pub(super) const JFIF_HEADER_LEN: usize = 14;

/// PNG chunks needed to decode and display the image. Text, Exif, time,
/// C2PA (`caBX`) and private ancillary chunks are dropped. Critical chunks
/// (uppercase first letter) are always kept because decoders require them.
pub(super) fn keep_png_chunk(kind: &[u8; 4]) -> bool {
    kind[0].is_ascii_uppercase()
        || matches!(
            kind,
            b"tRNS"
                | b"cHRM"
                | b"gAMA"
                | b"iCCP"
                | b"sBIT"
                | b"sRGB"
                | b"cICP"
                | b"mDCV"
                | b"mDCv"
                | b"cLLI"
                | b"cLLi"
                | b"bKGD"
                | b"pHYs"
                | b"acTL"
                | b"fcTL"
                | b"fdAT"
        )
}

/// WebP chunks needed to decode and display the image. EXIF, XMP, C2PA and
/// any other chunk is dropped.
pub(super) fn keep_webp_chunk(id: &[u8; 4]) -> bool {
    matches!(
        id,
        b"VP8 " | b"VP8L" | b"VP8X" | b"ALPH" | b"ANIM" | b"ANMF" | b"ICCP"
    )
}

// img-parts preserves everything from the first scan through EOF as one blob.
// Walk the later scan boundaries to remove inter-scan metadata and anything
// after the end of the image: trailers and appended images such as gain maps.
/// Returns the position just after the primary image's EOI marker.
pub(super) fn clean_scans(bytes: &[u8], mut pos: usize, output: &mut Vec<u8>) -> Result<usize> {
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
                return Ok(pos);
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
                // Colour and JFIF headers belong before the first scan, so
                // between scans every metadata segment goes.
                if metadata_marker(marker) {
                    output.extend_from_slice(&bytes[start..marker_start]);
                    start = pos;
                }
            }
        }
    }
    Err(invalid)
}

/// Removes all metadata except the orientation, which photos taken with the
/// camera turned need to display upright. Pixels are not re-encoded.
pub fn strip(input: Vec<u8>, format: ImageFormat) -> Result<Vec<u8>> {
    let kept_exif = orientation(&input).map(orientation_exif).transpose()?;
    let bytes = Bytes::from(input);
    match format {
        ImageFormat::Jpeg => {
            let mut jpeg = Jpeg::from_bytes(bytes)?;
            if jpeg.dimensions().is_none() || jpeg.segment_by_marker(0xda).is_none() {
                return Err(Error::Invalid("missing JPEG frame or scan"));
            }
            // Multi-picture files (Ultra HDR photos with a gain map, MPO
            // stereo pairs) keep only their primary image: the MPF index
            // and gain map XMP fail the allowlist, and `clean_scans` stops
            // at the primary image's EOI, dropping the images after it along
            // with their metadata.
            jpeg.segments_mut()
                .retain(|s| keep_jpeg_segment(s.marker(), s.contents()));
            for segment in jpeg.segments_mut() {
                if segment.marker() == 0xe0 && segment.contents().len() > JFIF_HEADER_LEN {
                    let mut header = segment.contents()[..JFIF_HEADER_LEN].to_vec();
                    header[12..].fill(0); // thumbnail width and height
                    *segment = JpegSegment::new_with_contents(0xe0, header.into());
                }
            }
            if kept_exif.is_some() {
                jpeg.set_exif(kept_exif);
            }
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
            png.chunks_mut().retain(|c| keep_png_chunk(&c.kind()));
            if kept_exif.is_some() {
                png.set_exif(kept_exif);
            }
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
            webp.chunks_mut().retain(|c| keep_webp_chunk(&c.id()));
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
            if kept_exif.is_some() {
                webp.set_exif(kept_exif);
            }
            Ok(webp.encoder().bytes().to_vec())
        }
        _ => Err(Error::Invalid("supported images are JPEG, PNG and WebP")),
    }
}

/// Decodes the image and turns it upright. Re-encoded output carries no
/// Exif, so an orientation tag would otherwise be lost and the photo shown
/// sideways.
pub fn decode_upright(input: &[u8]) -> Result<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(input))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

pub fn convert(input: &[u8], format: ImageFormat, limit: Option<u32>) -> Result<Vec<u8>> {
    let mut image = decode_upright(input)?;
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
