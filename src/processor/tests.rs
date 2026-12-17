use super::*;
use exif::{Field, In, Tag, Value, experimental::Writer};
use image::DynamicImage;
use img_parts::{
    ImageEXIF,
    jpeg::{Jpeg, JpegSegment},
    png::{Png, PngChunk},
    riff::{RiffChunk, RiffContent},
    webp::WebP,
};
use lopdf::{Document, Object, Stream, dictionary};
use std::{collections::HashSet, io::Cursor, thread};

fn image_bytes(format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(18, 12)
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

#[test]
fn gps_jpeg_inspects_then_cleans_without_changing_scan_bytes() {
    let original = image_bytes(ImageFormat::Jpeg);
    let mut jpeg = Jpeg::from_bytes(original.clone().into()).unwrap();
    let fields = [
        (Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
        (
            Tag::GPSLatitude,
            Value::Rational(vec![(51, 1).into(), (30, 1).into(), (0, 1).into()]),
        ),
        (Tag::Make, Value::Ascii(vec![b"Example camera".to_vec()])),
        (Tag::Model, Value::Ascii(vec![b"Camera B".to_vec()])),
        (
            Tag::DateTimeOriginal,
            Value::Ascii(vec![b"2000:01:01 12:34:56".to_vec()]),
        ),
    ]
    .map(|(tag, value)| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    });
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, true).unwrap();
    jpeg.set_exif(Some(tiff.into_inner().into()));
    for (marker, contents) in [
        (0xe1, &b"http://ns.adobe.com/xap/1.0/\0private"[..]),
        (0xed, b"Photoshop 3.0\0private"),
    ] {
        jpeg.segments_mut()
            .insert(0, JpegSegment::new_with_contents(marker, contents.into()));
    }
    let mut input = jpeg.encoder().bytes().to_vec();
    input.splice(
        input.len() - 2..input.len() - 2,
        [0xff, 0xed, 0, 5, 1, 2, 3],
    );
    input.extend_from_slice(b"private trailer");
    let summary = image_clean::inspect(&input).unwrap();
    assert!(summary.gps);
    assert_eq!(summary.tag_count, 5);
    assert!(summary.make.unwrap().contains("Example camera"));
    assert!(summary.model.unwrap().contains("Camera B"));
    assert!(summary.date_time.unwrap().contains("12:34:56"));
    let output = image_clean::strip(input, ImageFormat::Jpeg).unwrap();
    assert_eq!(output, original);
    assert_eq!(image_clean::inspect(&output).unwrap().tag_count, 0);
}

#[test]
fn png_removes_text_and_exif_preserving_compressed_pixels() {
    let original = image_bytes(ImageFormat::Png);
    let mut png = Png::from_bytes(original.clone().into()).unwrap();
    for kind in [*b"eXIf", *b"tEXt", *b"zTXt", *b"iTXt"] {
        png.chunks_mut()
            .insert(1, PngChunk::new(kind, b"private".as_slice().into()));
    }
    assert_eq!(
        image_clean::strip(png.encoder().bytes().to_vec(), ImageFormat::Png).unwrap(),
        original
    );
}

#[test]
fn webp_removes_metadata_and_clears_extended_header_flags() {
    let original = image_bytes(ImageFormat::WebP);
    let mut webp = WebP::from_bytes(original.clone().into()).unwrap();
    let header = vec![0x0c, 0, 0, 0, 17, 0, 0, 11, 0, 0];
    webp.chunks_mut().insert(
        0,
        RiffChunk::new(*b"VP8X", RiffContent::Data(header.into())),
    );
    for id in [*b"EXIF", *b"XMP ", *b"IPTC"] {
        webp.chunks_mut().push(RiffChunk::new(
            id,
            RiffContent::Data(b"private".as_slice().into()),
        ));
    }
    let output = image_clean::strip(webp.encoder().bytes().to_vec(), ImageFormat::WebP).unwrap();
    let mut clean = WebP::from_bytes(output.into()).unwrap();
    assert_eq!(
        clean
            .chunk_by_id(*b"VP8X")
            .unwrap()
            .content()
            .data()
            .unwrap()[0],
        0
    );
    clean.remove_chunks_by_id(*b"VP8X");
    assert_eq!(clean.encoder().bytes().as_ref(), original);
}

#[test]
fn converts_and_bounds_dimensions_without_upscaling() {
    let original = image_bytes(ImageFormat::Png);
    for (format, size, expected) in [
        (ImageFormat::Jpeg, 6, (6, 4)),
        (ImageFormat::WebP, 80, (18, 12)),
    ] {
        let out = image_clean::convert(&original, format, Some(size)).unwrap();
        assert_eq!(image::guess_format(&out).unwrap(), format);
        let decoded = image::load_from_memory(&out).unwrap();
        assert_eq!((decoded.width(), decoded.height()), expected);
    }
}

fn pdf(label: &str) -> Vec<u8> {
    let mut doc = Document::with_version("1.4");
    let author = doc.add_object(dictionary! {"Author" => Object::string_literal("Private author")});
    doc.trailer.set("Info", author);
    let meta = doc.add_object(Stream::new(
        dictionary! {"Type"=>"Metadata","Subtype"=>"XML"},
        b"<private/>".to_vec(),
    ));
    let pages = doc.new_object_id();
    let piece = dictionary! {"Illustrator" => dictionary! {"LastModified" => Object::string_literal("D:20000101"), "Private" => Object::string_literal("original artwork")}};
    let page = doc.add_object(dictionary!{"Type"=>"Page","Parent"=>pages,"Metadata"=>meta,"Label"=>Object::string_literal(label),"PieceInfo"=>piece.clone(),"LastModified"=>Object::string_literal("D:20000101")});
    doc.objects.insert(pages,dictionary!{"Type"=>"Pages","Count"=>1,"Kids"=>vec![page.into()],"MediaBox"=>vec![0.into(),0.into(),100.into(),100.into()]}.into());
    let root = doc
        .add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages,"Metadata"=>meta,"Alias"=>meta,"PieceInfo"=>piece,"LastModified"=>Object::string_literal("D:20000101")});
    doc.trailer.set("Root", root);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn pdf_scrub_and_merge_remove_info_and_xmp_and_keep_page_order() {
    let first = pdf("first");
    let second = pdf("second");
    let cleaned = pdf_clean::clean(&first).unwrap();
    let merged = pdf_clean::merge([Ok(first), Ok(second)]).unwrap();
    for (bytes, labels) in [(cleaned, vec!["first"]), (merged, vec!["first", "second"])] {
        let doc = Document::load_mem(&bytes).unwrap();
        assert!(!doc.trailer.has(b"Info"));
        assert!(!doc.catalog().unwrap().has(b"Metadata"));
        assert!(
            doc.objects
                .values()
                .any(|obj| obj.type_name().ok() == Some(b"ObjStm"))
        );
        for obj in doc.objects.values() {
            assert_ne!(obj.type_name().ok(), Some(b"Metadata".as_slice()));
            if let Ok(dict) = obj.as_dict() {
                assert!(!dict.has(b"Author"));
                assert!(!dict.has(b"PieceInfo"));
                assert!(!dict.has(b"LastModified"));
            }
        }
        let pages = doc.get_pages();
        assert_eq!(pages.len(), labels.len());
        for (id, label) in pages.values().zip(labels) {
            let page = doc.get_dictionary(*id).unwrap();
            assert_eq!(
                page.get(b"Label").unwrap().as_str().unwrap(),
                label.as_bytes()
            );
            assert!(!page.has(b"Metadata"));
            let parent = page.get(b"Parent").unwrap().as_reference().unwrap();
            assert!(doc.get_dictionary(parent).unwrap().has(b"MediaBox"));
        }
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        loop {
            let id = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("privacy-dropzone-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn concurrent_outputs_preserve_original_and_existing_names() {
    let dir = Scratch::new();
    let input = dir.0.join("-photo.jpg");
    let bytes = image_bytes(ImageFormat::Jpeg);
    fs::write(&input, &bytes).unwrap();
    let collision = dir.0.join("-photo_clean.jpg");
    fs::write(&collision, b"keep").unwrap();
    let paths = thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| clean(&input, &Options::default()).unwrap()))
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<HashSet<_>>()
    });
    for index in 1..=4 {
        let out = dir.0.join(format!("-photo_clean_{index}.jpg"));
        assert!(paths.contains(&out));
        assert_eq!(fs::read(out).unwrap(), bytes);
    }
    assert_eq!(fs::read(&collision).unwrap(), b"keep");
    assert_eq!(fs::read(&input).unwrap(), bytes);
}

#[test]
fn corrupt_and_empty_files_fail_without_replacing_inputs_or_stopping_batch() {
    let dir = Scratch::new();
    let fixtures: [&[u8]; 4] = [b"", b"%PDF-broken", b"\xff\xd8\xff", b"\x89PNG\r\n\x1a\n"];
    let mut paths = Vec::new();
    for (i, bytes) in fixtures.iter().enumerate() {
        let path = dir.0.join(format!("broken-{i}.jpg"));
        fs::write(&path, bytes).unwrap();
        paths.push(path);
    }
    let valid = dir.0.join("ok.jpg");
    let mut with_trailer = image_bytes(ImageFormat::Jpeg);
    with_trailer.extend_from_slice(b"private");
    fs::write(&valid, &with_trailer).unwrap();
    paths.push(valid.clone());
    let options = Options {
        overwrite: true,
        ..Options::default()
    };
    let results: Vec<_> = batch(&paths, &options).map(|(_, r)| r).collect();
    assert!(results[..4].iter().all(Result::is_err));
    assert_eq!(results[4].as_ref().unwrap(), &valid);
    assert_eq!(fs::read(valid).unwrap(), image_bytes(ImageFormat::Jpeg));
    for (path, bytes) in paths.iter().zip(fixtures) {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 5);
}

fn solid(format: ImageFormat, value: u8) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 8, image::Rgb([value; 3])))
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// H1: --overwrite with a format change must not replace a different original.
#[test]
fn overwrite_never_replaces_another_input_or_unnamed_sibling() {
    let dir = Scratch::new();
    let png = dir.0.join("a.png");
    let jpg = dir.0.join("a.jpg");
    let jpg_original = solid(ImageFormat::Jpeg, 200);
    fs::write(&png, solid(ImageFormat::Png, 10)).unwrap();
    fs::write(&jpg, &jpg_original).unwrap();
    let options = Options {
        overwrite: true,
        format: Some(ImageFormat::Jpeg),
        ..Options::default()
    };
    let paths = [png.clone(), jpg.clone()];
    let results: Vec<_> = batch(&paths, &options).map(|(_, r)| r).collect();
    assert!(results[0].is_err(), "a.png must not replace input a.jpg");
    // a.jpg itself was re-encoded in place (it is its own input), never swapped for a.png.
    let jpg_after = image::load_from_memory(&fs::read(&jpg).unwrap()).unwrap();
    assert!(jpg_after.to_rgb8().pixels().all(|p| p.0[0] > 150));

    // Same rule for a sibling that is not part of the batch at all.
    let sibling = dir.0.join("b.jpg");
    let other = dir.0.join("b.png");
    fs::write(&sibling, b"user's unrelated file").unwrap();
    fs::write(&other, solid(ImageFormat::Png, 10)).unwrap();
    assert!(clean(&other, &options).is_err());
    assert_eq!(fs::read(&sibling).unwrap(), b"user's unrelated file");
}

// H1: with --output-dir, two same-named inputs must not clobber each other's output.
#[test]
fn overwrite_into_output_dir_keeps_earlier_batch_outputs() {
    let dir = Scratch::new();
    let (a, b, out) = (dir.0.join("a"), dir.0.join("b"), dir.0.join("out"));
    for d in [&a, &b, &out] {
        fs::create_dir(d).unwrap();
    }
    fs::write(out.join("photo.jpg"), b"stale result from an earlier run").unwrap();
    let first = solid(ImageFormat::Jpeg, 10);
    fs::write(a.join("photo.jpg"), &first).unwrap();
    fs::write(b.join("photo.jpg"), solid(ImageFormat::Jpeg, 240)).unwrap();
    let options = Options {
        overwrite: true,
        output_dir: Some(out.clone()),
        ..Options::default()
    };
    let paths = [a.join("photo.jpg"), b.join("photo.jpg")];
    let results: Vec<_> = batch(&paths, &options).map(|(_, r)| r).collect();
    // Replacing a stale file in the explicit output directory is allowed…
    assert_eq!(results[0].as_ref().unwrap(), &out.join("photo.jpg"));
    // …but the second input must not replace the first input's fresh output.
    assert!(results[1].is_err());
    assert_eq!(
        fs::read(out.join("photo.jpg")).unwrap(),
        image_clean::strip(first, ImageFormat::Jpeg).unwrap()
    );
}

// H2: the fallbacks used when RENAME_NOREPLACE is unsupported (NFS, FUSE)
// must claim names atomically and never replace an existing file.
#[test]
fn no_replace_fallbacks_refuse_existing_targets() {
    let dir = Scratch::new();
    for strategy in [
        link_new as fn(&Path, &Path) -> io::Result<()>,
        placeholder_new,
    ] {
        let from = dir.0.join("temp");
        let taken = dir.0.join("taken.jpg");
        let free = dir.0.join("free.jpg");
        fs::write(&from, b"new").unwrap();
        fs::write(&taken, b"keep").unwrap();
        let err = strategy(&from, &taken).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&taken).unwrap(), b"keep");
        assert_eq!(fs::read(&from).unwrap(), b"new");
        strategy(&from, &free).unwrap();
        assert_eq!(fs::read(&free).unwrap(), b"new");
        assert!(!from.exists());
        fs::remove_file(&taken).unwrap();
        fs::remove_file(&free).unwrap();
    }
}

// H3: outputs mirror the source's permissions; --overwrite keeps the original's mode.
#[test]
fn outputs_and_in_place_overwrites_keep_source_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new();
    for (name, bits) in [("public.jpg", 0o644), ("private.jpg", 0o600)] {
        let path = dir.0.join(name);
        fs::write(&path, image_bytes(ImageFormat::Jpeg)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
        let copy = clean(&path, &Options::default()).unwrap();
        assert_eq!(mode(&copy), bits);
        let options = Options {
            overwrite: true,
            ..Options::default()
        };
        assert_eq!(clean(&path, &options).unwrap(), path);
        assert_eq!(mode(&path), bits);
    }
}

// H4: --overwrite through a symlink must clean the real file and keep the link.
#[test]
fn overwrite_through_symlink_cleans_target_and_keeps_link() {
    let dir = Scratch::new();
    let real = dir.0.join("real.jpg");
    let link = dir.0.join("link.jpg");
    let mut dirty = image_bytes(ImageFormat::Jpeg);
    dirty.extend_from_slice(b"private trailer");
    fs::write(&real, &dirty).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let options = Options {
        overwrite: true,
        ..Options::default()
    };
    let out = batch(std::slice::from_ref(&link), &options)
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(out, fs::canonicalize(&real).unwrap());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&real).unwrap(), image_bytes(ImageFormat::Jpeg));
}

// H5: FIFOs and devices fail promptly instead of hanging or reading forever.
#[test]
fn fifo_and_device_inputs_fail_without_blocking() {
    use rustix::fs::{CWD, FileType, Mode, mknodat};
    use std::{sync::mpsc, time::Duration};
    let dir = Scratch::new();
    let fifo = dir.0.join("pipe.jpg");
    mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let device = dir.0.join("zero.jpg");
    std::os::unix::fs::symlink("/dev/zero", &device).unwrap();
    let paths = vec![fifo, device];
    let (tx, rx) = mpsc::channel();
    let worker = paths.clone();
    thread::spawn(move || {
        let failures = batch(&worker, &Options::default())
            .filter(|(_, r)| r.is_err())
            .count();
        let _ = tx.send(failures);
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok(2));
    assert!(read_regular(&paths[0]).is_err());
}

// Hostile but valid filenames: quotes, spaces, leading dash, non-UTF-8 bytes.
#[test]
fn hostile_filenames_are_cleaned_beside_the_original() {
    use std::os::unix::ffi::OsStrExt;
    let dir = Scratch::new();
    for raw in [&b"-it's a \"photo\".jpg"[..], b"caf\xe9 \xff.jpeg"] {
        let path = dir.0.join(OsStr::from_bytes(raw));
        fs::write(&path, image_bytes(ImageFormat::Jpeg)).unwrap();
        let out = clean(&path, &Options::default()).unwrap();
        let mut expected = path.file_stem().unwrap().to_os_string();
        expected.push("_clean.");
        expected.push(path.extension().unwrap());
        assert_eq!(out, dir.0.join(expected));
        assert_eq!(fs::read(&path).unwrap(), image_bytes(ImageFormat::Jpeg));
    }
}

#[test]
fn detects_document_portal_folders() {
    for dir in [
        "/run/user/1000/doc/GAmbqdZdWo4uUrEYIxXoGA",
        "/run/user/1000/doc/GAmbqdZdWo4uUrEYIxXoGA/sub",
        "/run/flatpak/doc/GAmbqdZdWo4uUrEYIxXoGA",
    ] {
        assert!(in_document_portal(Path::new(dir)), "{dir}");
    }
    for dir in [
        "/run/user/1000/doc",
        "/run/user/1000/docs/x",
        "/home/user/run/user/1000/doc/x",
        "/run/media/user/Drive",
        "run/user/1000/doc/x",
        ".",
    ] {
        assert!(!in_document_portal(Path::new(dir)), "{dir}");
    }
}

/// Insert `(marker, contents)` segments right after the JFIF header.
fn jpeg_with_segments(original: &[u8], segments: &[(u8, &[u8])]) -> Vec<u8> {
    let mut jpeg = Jpeg::from_bytes(original.to_vec().into()).unwrap();
    for (i, (marker, contents)) in segments.iter().enumerate() {
        jpeg.segments_mut().insert(
            1 + i,
            JpegSegment::new_with_contents(*marker, contents.to_vec().into()),
        );
    }
    jpeg.encoder().bytes().to_vec()
}

#[test]
fn jpeg_drops_c2pa_vendor_segments_and_comments() {
    let original = image_bytes(ImageFormat::Jpeg);
    let jumbf: &[u8] = b"JP\0\0\0\0\0\x01jumbc2pa private manifest";
    let input = jpeg_with_segments(
        &original,
        &[
            (0xeb, jumbf),                                  // APP11 C2PA / JUMBF
            (0xec, b"Ducky\0private copyright"),            // APP12
            (0xe3, b"vendor private"),                      // APP3
            (0xe2, b"FPXR\0private"),                       // APP2, not ICC
            (0xe0, b"JFXX\0\x10private thumbnail"),         // APP0 extension
            (0xef, b"private"),                             // APP15
            (0xfe, b"private comment"),                     // COM
        ],
    );
    let output = image_clean::strip(input, ImageFormat::Jpeg).unwrap();
    assert_eq!(output, original);
    assert!(!output.windows(7).any(|w| w == b"private"));
}

#[test]
fn jpeg_keeps_colour_data_and_blanks_jfif_thumbnail() {
    let original = image_bytes(ImageFormat::Jpeg);
    let icc: &[u8] = b"ICC_PROFILE\0\x01\x01profile bytes";
    let adobe: &[u8] = b"Adobe\0\x64\0\0\0\0\x01";
    let kept = jpeg_with_segments(&original, &[(0xe2, icc), (0xee, adobe)]);
    assert_eq!(
        image_clean::strip(kept.clone(), ImageFormat::Jpeg).unwrap(),
        kept
    );

    // A JFIF header with a 1x1 RGB thumbnail.
    let mut jpeg = Jpeg::from_bytes(original.clone().into()).unwrap();
    let mut jfif = b"JFIF\0\x01\x02\0\0\x01\0\x01".to_vec();
    jfif.extend_from_slice(&[1, 1, 0xaa, 0xbb, 0xcc]);
    jpeg.segments_mut()
        .insert(0, JpegSegment::new_with_contents(0xe0, jfif.into()));
    jpeg.segments_mut().remove(1); // the encoder's own JFIF header
    let output = image_clean::strip(jpeg.encoder().bytes().to_vec(), ImageFormat::Jpeg).unwrap();
    let clean = Jpeg::from_bytes(output.into()).unwrap();
    let header = clean.segment_by_marker(0xe0).unwrap().contents();
    assert_eq!(header.as_ref(), b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");
}

#[test]
fn png_drops_c2pa_and_private_chunks_and_keeps_colour_chunks() {
    let original = image_bytes(ImageFormat::Png);
    let mut png = Png::from_bytes(original.clone().into()).unwrap();
    for kind in [*b"pHYs", *b"gAMA"] {
        png.chunks_mut()
            .insert(1, PngChunk::new(kind, vec![0, 0, 0, 1].into()));
    }
    let kept = png.clone().encoder().bytes().to_vec();
    for kind in [*b"caBX", *b"tIME", *b"prVW", *b"vpAg", *b"sPLT"] {
        png.chunks_mut()
            .insert(1, PngChunk::new(kind, b"private".as_slice().into()));
    }
    let output = image_clean::strip(png.encoder().bytes().to_vec(), ImageFormat::Png).unwrap();
    assert_eq!(output, kept);
}

#[test]
fn webp_drops_c2pa_and_unknown_chunks() {
    let original = image_bytes(ImageFormat::WebP);
    let mut webp = WebP::from_bytes(original.clone().into()).unwrap();
    for id in [*b"C2PA", *b"XYZW"] {
        webp.chunks_mut().push(RiffChunk::new(
            id,
            RiffContent::Data(b"private".as_slice().into()),
        ));
    }
    let output = image_clean::strip(webp.encoder().bytes().to_vec(), ImageFormat::WebP).unwrap();
    assert_eq!(output, original);
}

/// Exif with a GPS position and the given orientation, as a raw TIFF blob.
fn exif_with_orientation(orientation: u16) -> Vec<u8> {
    let fields = [
        (Tag::Orientation, Value::Short(vec![orientation])),
        (Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
        (Tag::Make, Value::Ascii(vec![b"Example camera".to_vec()])),
    ]
    .map(|(tag, value)| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    });
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    tiff.into_inner()
}

fn with_exif(format: ImageFormat, exif: Vec<u8>) -> Vec<u8> {
    let original = image_bytes(format);
    match format {
        ImageFormat::Jpeg => {
            let mut jpeg = Jpeg::from_bytes(original.into()).unwrap();
            jpeg.set_exif(Some(exif.into()));
            jpeg.encoder().bytes().to_vec()
        }
        ImageFormat::Png => {
            let mut png = Png::from_bytes(original.into()).unwrap();
            png.set_exif(Some(exif.into()));
            png.encoder().bytes().to_vec()
        }
        ImageFormat::WebP => {
            let mut webp = WebP::from_bytes(original.into()).unwrap();
            webp.set_exif(Some(exif.into()));
            webp.encoder().bytes().to_vec()
        }
        _ => unreachable!(),
    }
}

/// Orientation as an image viewer would read it.
fn decoded_orientation(bytes: &[u8]) -> image::metadata::Orientation {
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .unwrap()
        .into_decoder()
        .unwrap();
    decoder.orientation().unwrap()
}

#[test]
fn strip_keeps_only_the_orientation_tag() {
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        let input = with_exif(format, exif_with_orientation(6));
        let before = image_clean::inspect(&input).unwrap();
        assert!(before.gps, "{format:?}");
        assert_eq!(
            before.tag_count, 2,
            "{format:?}: orientation is not counted"
        );
        let output = image_clean::strip(input, format).unwrap();
        assert_eq!(
            decoded_orientation(&output),
            image::metadata::Orientation::Rotate90,
            "{format:?}"
        );
        let after = exif::Reader::new()
            .read_from_container(&mut Cursor::new(&output))
            .unwrap();
        let tags: Vec<_> = after.fields().map(|f| f.tag).collect();
        assert_eq!(tags, [Tag::Orientation], "{format:?}");
        let summary = image_clean::inspect(&output).unwrap();
        assert!(!summary.gps && summary.make.is_none(), "{format:?}");
        assert_eq!(summary.tag_count, 0, "{format:?}");
        image::load_from_memory(&output).unwrap();
    }
}

#[test]
fn strip_drops_exif_entirely_when_orientation_is_normal() {
    let original = image_bytes(ImageFormat::Jpeg);
    let input = with_exif(ImageFormat::Jpeg, exif_with_orientation(1));
    assert_eq!(
        image_clean::strip(input, ImageFormat::Jpeg).unwrap(),
        original
    );
}

#[test]
fn convert_applies_orientation_to_pixels() {
    for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
        let input = with_exif(format, exif_with_orientation(6));
        for target in [ImageFormat::Jpeg, ImageFormat::WebP] {
            let output = image_clean::convert(&input, target, None).unwrap();
            let image = image::load_from_memory(&output).unwrap();
            assert_eq!(
                (image.width(), image.height()),
                (12, 18),
                "{format:?}->{target:?}"
            );
            assert_eq!(
                decoded_orientation(&output),
                image::metadata::Orientation::NoTransforms
            );
        }
    }
}

/// An Ultra HDR JPEG as phones save it: the primary image with Exif, gain
/// map XMP and an MPF index, followed by a gain map JPEG with its own
/// metadata.
fn ultra_hdr_jpeg(primary: &[u8]) -> Vec<u8> {
    let mut jpeg = Jpeg::from_bytes(primary.to_vec().into()).unwrap();
    jpeg.set_exif(Some(exif_with_orientation(1).into()));
    for (marker, contents) in [
        (0xe2, &b"MPF\0MM\0\x2a\0\0\0\x08 index"[..]),
        (
            0xe1,
            b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta hdrgm:Version=\"1.0\"/>",
        ),
    ] {
        let at = jpeg.segments().len() - 4;
        jpeg.segments_mut()
            .insert(at, JpegSegment::new_with_contents(marker, contents.into()));
    }
    let mut bytes = jpeg.encoder().bytes().to_vec();
    let gain_map = jpeg_with_segments(
        &image_bytes(ImageFormat::Jpeg),
        &[
            (0xe1, b"http://ns.adobe.com/xap/1.0/\0<hdrgm:GainMapMax/>"),
            (0xfe, b"private comment in gain map"),
        ],
    );
    bytes.extend_from_slice(&gain_map);
    bytes
}

#[test]
fn ultra_hdr_jpeg_keeps_only_the_primary_image() {
    let primary = image_bytes(ImageFormat::Jpeg);
    let input = ultra_hdr_jpeg(&primary);
    assert!(image_clean::inspect(&input).unwrap().gps);
    let output = image_clean::strip(input.clone(), ImageFormat::Jpeg).unwrap();
    assert_eq!(output, primary);
    let soi_count = output.windows(3).filter(|w| w == b"\xff\xd8\xff").count();
    assert_eq!(soi_count, 1, "gain map image must be removed");
    image::load_from_memory(&output).unwrap();

    // Converting decodes only the primary image, so it works too.
    let converted = image_clean::convert(&input, ImageFormat::WebP, None).unwrap();
    image::load_from_memory(&converted).unwrap();
}

fn section<'a>(details: &'a details::Details, title: &str) -> &'a details::Section {
    details
        .sections
        .iter()
        .find(|s| s.title == title)
        .unwrap_or_else(|| panic!("no {title} section in {details:#?}"))
}

fn value<'a>(section: &'a details::Section, label: &str) -> &'a str {
    section
        .fields
        .iter()
        .find(|f| f.label == label)
        .map(|f| f.value.as_str())
        .unwrap_or_else(|| panic!("no {label} in {section:#?}"))
}

#[test]
fn image_details_group_exif_into_readable_sections() {
    let fields = [
        (Tag::Orientation, Value::Short(vec![6])),
        (Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
        (
            Tag::GPSLatitude,
            Value::Rational(vec![(51, 1).into(), (30, 1).into(), (0, 1).into()]),
        ),
        (Tag::GPSLongitudeRef, Value::Ascii(vec![b"W".to_vec()])),
        (
            Tag::GPSLongitude,
            Value::Rational(vec![(0, 1).into(), (7, 1).into(), (30, 1).into()]),
        ),
        (Tag::Make, Value::Ascii(vec![b"Example camera".to_vec()])),
        (Tag::BodySerialNumber, Value::Ascii(vec![b"SN12345".to_vec()])),
        (
            Tag::DateTimeOriginal,
            Value::Ascii(vec![b"2000:01:01 12:34:56".to_vec()]),
        ),
        (Tag::Artist, Value::Ascii(vec![b"Jo Example".to_vec()])),
        (Tag::ExposureTime, Value::Rational(vec![(1, 250).into()])),
    ]
    .map(|(tag, value)| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    });
    let mut writer = Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    let mut jpeg = Jpeg::from_bytes(with_exif(ImageFormat::Jpeg, tiff.into_inner()).into()).unwrap();
    let xmp = [
        &b"http://ns.adobe.com/xap/1.0/\0"[..],
        br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:CreatorTool="Photo Editor 9"><dc:creator xmlns:dc="http://purl.org/dc/elements/1.1/"><rdf:Seq><rdf:li>Jo Example</rdf:li></rdf:Seq></dc:creator></rdf:Description></rdf:RDF></x:xmpmeta>"#,
    ]
    .concat();
    jpeg.segments_mut()
        .insert(1, JpegSegment::new_with_contents(0xe1, xmp.into()));
    jpeg.segments_mut()
        .insert(1, JpegSegment::new_with_contents(0xfe, b"shot on holiday".to_vec().into()));
    let input = jpeg.encoder().bytes().to_vec();

    let details = details::image(&input, ImageFormat::Jpeg);
    assert_eq!(
        value(section(&details, "Location"), "Coordinates"),
        "51.50000° N, 0.12500° W"
    );
    let camera = section(&details, "Camera & Software");
    assert_eq!(value(camera, "Make"), "Example camera");
    assert_eq!(value(camera, "Camera serial number"), "SN12345");
    assert!(value(section(&details, "Date & Time"), "Taken").contains("12:34:56"));
    assert_eq!(
        value(section(&details, "Description & Ownership"), "Artist"),
        "Jo Example"
    );
    assert!(value(section(&details, "Camera Settings"), "Exposure time").contains("1/250"));
    let other = section(&details, "Other Embedded Data");
    assert_eq!(value(other, "Comment"), "shot on holiday");
    assert_eq!(value(other, "Creator Tool"), "Photo Editor 9");
    assert_eq!(value(other, "creator"), "Jo Example");
    // Orientation is kept, so it is a note rather than a listed field.
    assert!(details.sections.iter().flat_map(|s| &s.fields).all(|f| f.label != "Orientation"));
    assert_eq!(details.notes.len(), 1);

    // After cleaning there is nothing left to list.
    let cleaned = image_clean::strip(input, ImageFormat::Jpeg).unwrap();
    assert!(details::image(&cleaned, ImageFormat::Jpeg).is_empty());
}

#[test]
fn image_details_list_png_text_and_gain_maps() {
    let mut png = Png::from_bytes(image_bytes(ImageFormat::Png).into()).unwrap();
    let at = png.chunks().len() - 1;
    png.chunks_mut().insert(
        at,
        PngChunk::new(*b"tEXt", b"Author\0Jo Example".to_vec().into()),
    );
    png.chunks_mut().insert(
        at,
        PngChunk::new(*b"tIME", vec![0x07, 0xd0, 1, 2, 3, 4, 5].into()),
    );
    let details = details::image(&png.encoder().bytes(), ImageFormat::Png);
    assert_eq!(value(section(&details, "Text Fields"), "Author"), "Jo Example");
    assert_eq!(
        value(section(&details, "Other Embedded Data"), "Last modified"),
        "2000-01-02 03:04:05 UTC"
    );

    let hdr = ultra_hdr_jpeg(&image_bytes(ImageFormat::Jpeg));
    let details = details::image(&hdr, ImageFormat::Jpeg);
    let other = section(&details, "Other Embedded Data");
    assert!(other.fields.iter().any(|f| f.label == "Multi-picture index"));
    assert!(other.fields.iter().any(|f| f.label.starts_with("Extra images")));
}

#[test]
fn pdf_details_show_document_information_xmp_and_ids() {
    let mut doc = Document::load_mem(&pdf("doc")).unwrap();
    let info = doc.trailer.get(b"Info").unwrap().as_reference().unwrap();
    let dict = doc.get_dictionary_mut(info).unwrap();
    dict.set("CreationDate", Object::string_literal("D:20240305142233+01'00'"));
    // UTF-16BE with a byte order mark, as many apps write it.
    let mut title = vec![0xfe, 0xff];
    title.extend("Lease ✓".encode_utf16().flat_map(u16::to_be_bytes));
    dict.set("Title", Object::String(title, lopdf::StringFormat::Hexadecimal));
    doc.trailer.set(
        "ID",
        vec![
            Object::String(vec![0xab, 0xcd], lopdf::StringFormat::Hexadecimal),
            Object::String(vec![0xab, 0xcd], lopdf::StringFormat::Hexadecimal),
        ],
    );
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let details = details::pdf(&bytes).unwrap();
    let info = section(&details, "Document Information");
    assert_eq!(value(info, "Author"), "Private author");
    assert_eq!(value(info, "Title"), "Lease ✓");
    assert_eq!(value(info, "Created"), "2024-03-05 14:22:33 +01:00");
    let other = section(&details, "Other Embedded Data");
    assert_eq!(value(other, "Document ID"), "abcd");
    assert!(other.fields.iter().any(|f| f.label == "XMP metadata"));
    assert!(other.fields.iter().any(|f| f.label == "Application private data"));

    let cleaned = pdf_clean::clean(&bytes).unwrap();
    assert!(details::pdf(&cleaned).unwrap().is_empty());
}
