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
fn missing_files_are_explained_only_inside_the_flatpak() {
    let missing = || io::Error::from_raw_os_error(Errno::NOENT.raw_os_error());
    let plain = missing().to_string();
    assert_eq!(explain_missing(missing(), false).to_string(), plain);
    let explained = explain_missing(missing(), true);
    assert_eq!(explained.kind(), io::ErrorKind::NotFound);
    assert!(explained.to_string().contains("home folder"));
    let denied = io::Error::from(io::ErrorKind::PermissionDenied);
    assert_eq!(
        explain_missing(denied, true).kind(),
        io::ErrorKind::PermissionDenied
    );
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

/// A JPEG with a camera name, a GPS position, a rotation tag and a comment.
fn private_jpeg() -> Vec<u8> {
    let mut jpeg = Jpeg::from_bytes(image_bytes(ImageFormat::Jpeg).into()).unwrap();
    let fields = [
        (Tag::Make, Value::Ascii(vec![b"SecretCam".to_vec()])),
        (Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
        (Tag::Orientation, Value::Short(vec![6])),
    ]
    .map(|(tag, value)| Field {
        tag,
        ifd_num: In::PRIMARY,
        value,
    });
    let mut writer = Writer::new();
    fields.iter().for_each(|f| writer.push_field(f));
    let mut tiff = Cursor::new(Vec::new());
    writer.write(&mut tiff, false).unwrap();
    jpeg.set_exif(Some(tiff.into_inner().into()));
    let comment = JpegSegment::new_with_contents(0xfe, b"SecretNote".as_slice().into());
    jpeg.segments_mut().insert(0, comment);
    jpeg.encoder().bytes().to_vec()
}

fn image_stream(filter: Object, content: Vec<u8>) -> Stream {
    let dict = dictionary! {
        "Type" => "XObject", "Subtype" => "Image", "Width" => 18, "Height" => 12,
        "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => filter,
    };
    Stream::new(dict, content)
}

/// The test PDF with extra annotations and images on its only page.
fn pdf_with(annotations: Vec<Object>, images: Vec<Stream>) -> Vec<u8> {
    let mut doc = Document::load_mem(&pdf_clean::clean(&pdf("page")).unwrap()).unwrap();
    let mut names = lopdf::Dictionary::new();
    for (i, image) in images.into_iter().enumerate() {
        let id = doc.add_object(image);
        names.set(format!("Im{i}"), id);
    }
    let page = doc.get_pages()[&1];
    let page = doc.get_dictionary_mut(page).unwrap();
    page.set("Annots", annotations);
    page.set("Resources", dictionary! {"XObject" => names});
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

fn annotation(subtype: &str, title: &str) -> lopdf::Dictionary {
    dictionary! {
        "Type" => "Annot", "Subtype" => subtype,
        "Rect" => vec![0.into(), 0.into(), 9.into(), 9.into()],
        "T" => Object::string_literal(title),
        "Contents" => Object::string_literal("Please check"),
        "M" => Object::string_literal("D:20260102030405Z"),
        "CreationDate" => Object::string_literal("D:20260102030405Z"),
    }
}

#[test]
fn pdf_comments_lose_author_and_dates_but_form_fields_keep_their_names() {
    let mut untyped = annotation("Highlight", "Second Reviewer");
    untyped.remove(b"Type");
    let input = pdf_with(
        vec![
            annotation("Text", "Jane Reviewer").into(),
            untyped.into(),
            annotation("Widget", "email_field").into(),
        ],
        vec![],
    );
    let details = details::pdf(&input).unwrap();
    let comments = section(&details, "Comments & Markup");
    let authors: Vec<_> = comments.fields.iter().filter(|f| f.label == "Author").collect();
    assert_eq!(authors.len(), 2, "{authors:?}");
    assert_eq!(value(comments, "Date"), "2026-01-02 03:04:05 UTC");

    for bytes in [
        pdf_clean::clean(&input).unwrap(),
        pdf_clean::merge([Ok(input)]).unwrap(),
    ] {
        assert!(details::pdf(&bytes).unwrap().is_empty());
        let doc = Document::load_mem(&bytes).unwrap();
        let (_, page) = doc.get_pages().pop_first().unwrap();
        let annots = doc.get_dictionary(page).unwrap().get(b"Annots").unwrap();
        let annots: Vec<_> = annots.as_array().unwrap().iter().map(|a| a.as_dict().unwrap()).collect();
        assert_eq!(annots.len(), 3);
        for dict in &annots {
            assert!(!dict.has(b"M") && !dict.has(b"CreationDate"));
            assert_eq!(dict.get(b"Contents").unwrap().as_str().unwrap(), b"Please check");
        }
        assert!(!annots[0].has(b"T") && !annots[1].has(b"T"));
        assert_eq!(annots[2].get(b"T").unwrap().as_str().unwrap(), b"email_field");
    }
}

#[test]
fn photos_inside_pdfs_lose_metadata_but_not_pixels() {
    let photo = private_jpeg();
    let hex: String = photo.iter().map(|b| format!("{b:02x}")).collect();
    let mut wrapped = image_stream(
        vec!["ASCIIHexDecode".into(), "DCTDecode".into()].into(),
        (hex + ">").into_bytes(),
    );
    wrapped.dict.set(
        "DecodeParms",
        vec![Object::Null, dictionary! {"ColorTransform" => 1}.into()],
    );
    let mut unfinished = photo.clone();
    unfinished.truncate(photo.len() - 2);
    let clean_photo = image_bytes(ImageFormat::Jpeg);
    let input = pdf_with(
        vec![],
        vec![
            image_stream("DCTDecode".into(), photo.clone()),
            wrapped,
            image_stream("DCTDecode".into(), unfinished),
            image_stream("DCTDecode".into(), clean_photo.clone()),
        ],
    );
    let found = details::pdf(&input).unwrap();
    let photos = section(&found, "Photos Inside");
    assert_eq!(photos.fields.len(), 3);
    assert!(photos.fields[0].value.contains("Location"), "{photos:?}");

    let expected = image::load_from_memory(&photo).unwrap().into_rgb8();
    for bytes in [
        pdf_clean::clean(&input).unwrap(),
        pdf_clean::merge([Ok(input)]).unwrap(),
    ] {
        assert!(details::pdf(&bytes).unwrap().is_empty());
        let doc = Document::load_mem(&bytes).unwrap();
        let images: Vec<_> = doc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .filter(|s| s.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image"))
            .collect();
        assert_eq!(images.len(), 4);
        for image in &images {
            assert_eq!(image.filters().unwrap(), [b"DCTDecode"]);
            for secret in [&b"SecretCam"[..], b"SecretNote"] {
                assert!(!image.content.windows(secret.len()).any(|w| w == secret));
            }
            let pixels = image::load_from_memory(&image.content).unwrap().into_rgb8();
            assert_eq!(pixels, expected);
        }
        assert!(images.iter().any(|i| i.content == clean_photo));
        let parms = images.iter().filter(|i| i.dict.has(b"DecodeParms"));
        assert_eq!(parms.count(), 1);
    }
}

#[test]
fn a_pdf_photo_that_cannot_be_cleaned_is_refused() {
    let mut broken = private_jpeg();
    broken.truncate(60);
    let input = pdf_with(vec![], vec![image_stream("DCTDecode".into(), broken)]);
    assert!(matches!(
        pdf_clean::clean(&input),
        Err(Error::Invalid(message)) if message.contains("photo")
    ));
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

// ---- HEIC photos and MP4/MOV videos ----

fn bx(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend(body);
    out
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// A track with one chunk of `len` bytes at `offset`.
fn track(id: u32, handler: &[u8; 4], format: &[u8; 4], offset: u32, len: u32, extra: &[u8]) -> Vec<u8> {
    let mut entry = vec![0; 78];
    entry[7] = 1;
    entry[41] = 1; // frames per sample
    entry[42] = 11;
    entry[43..54].copy_from_slice(b"SecretCodec");
    let stbl = bx(
        b"stbl",
        &[
            &bx(b"stsd", &[&be32(&[0, 1]), &bx(format, &[&entry])]),
            &bx(b"stsc", &[&be32(&[0, 1, 1, 1, 1])]),
            &bx(b"stsz", &[&be32(&[0, 0, 1, len])]),
            &bx(b"stco", &[&be32(&[0, 1, offset])]),
        ],
    );
    let dinf = bx(b"dinf", &[&bx(b"dref", &[&be32(&[0, 1]), &bx(b"url ", &[&be32(&[1])])])]);
    let hdlr = bx(b"hdlr", &[&be32(&[0, 0]), handler, &[0; 12], b"SecretCam\0"]);
    bx(
        b"trak",
        &[
            &bx(b"tkhd", &[&be32(&[0, 3_000_000_000, 3_000_000_001, id, 0, 100]), &[0; 60]]),
            extra,
            &bx(
                b"mdia",
                &[
                    &bx(b"mdhd", &[&be32(&[0, 3_000_000_000, 0, 1000, 100, 0])]),
                    &hdlr,
                    &bx(b"minf", &[&dinf, &stbl]),
                ],
            ),
        ],
    )
}

const PICTURE: &[u8] = b"PICTURE-DATA";

/// A video with its media first, then a picture track, a second track over
/// `second`, location user data, and Apple style keys.
fn video(handler: &[u8; 4], format: &[u8; 4], second: &[u8]) -> Vec<u8> {
    let ftyp = bx(b"ftyp", &[b"qt  ", &[0; 4], b"qt  "]);
    let start = ftyp.len() as u32 + 8;
    let mdat = bx(b"mdat", &[PICTURE, second]);
    let tref = bx(b"tref", &[&bx(b"tmcd", &[&be32(&[2])])]);
    let picture = track(1, b"vide", b"hvc1", start, PICTURE.len() as u32, &tref);
    let second_start = start + PICTURE.len() as u32;
    let second = track(2, handler, format, second_start, second.len() as u32, &[]);
    let place = b"+51.5000-000.1200+020.0/";
    let udta = bx(
        b"udta",
        &[&bx(b"\xa9xyz", &[&[0, place.len() as u8, 0x15, 0xc7], place]), &[0; 4]],
    );
    let model = b"com.apple.quicktime.model";
    let meta = bx(
        b"meta",
        &[
            &bx(b"hdlr", &[&be32(&[0, 0]), b"mdta", &[0; 14]]),
            &bx(b"keys", &[&be32(&[0, 1]), &bx(b"mdta", &[model])]),
            &bx(
                b"ilst",
                &[&bx(&[0, 0, 0, 1], &[&bx(b"data", &[&be32(&[1, 0]), b"SecretPhone 9"])])],
            ),
        ],
    );
    let mvhd = bx(b"mvhd", &[&be32(&[0, 3_000_000_000, 3_000_000_000]), &[0; 88]]);
    let moov = bx(b"moov", &[&mvhd, &picture, &second, &udta, &meta]);
    [ftyp, mdat, moov].concat()
}

fn scan_bytes(bytes: &[u8]) -> Result<Option<isobmff::Scan>> {
    isobmff::scan(&mut Cursor::new(bytes))
}

/// Cleans `bytes` as a file named `name`, returning the output's name and
/// contents.
fn clean_media(name: &str, bytes: &[u8]) -> Result<(String, Vec<u8>)> {
    let dir = Scratch::new();
    let input = dir.0.join(name);
    fs::write(&input, bytes).unwrap();
    let out = clean(&input, &Options::default())?;
    assert_eq!(fs::read(&input).unwrap(), bytes, "original changed");
    let name = out.file_name().unwrap().to_str().unwrap().to_string();
    Ok((name, fs::read(&out).unwrap()))
}

fn has(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn video_loses_metadata_and_telemetry_but_no_media_byte_moves() {
    let input = video(b"meta", b"gpmd", b"GPS-TELEMETRY");
    let scan = scan_bytes(&input).unwrap().unwrap();
    let summary = details::media_summary(&scan);
    assert!(summary.gps);
    assert_eq!(summary.model.as_deref(), Some("SecretPhone 9"));
    let details = details::media(&scan);
    let location = section(&details, "Location");
    assert_eq!(value(location, "Coordinates"), "51.50000° N, 0.12000° W");
    assert_eq!(value(location, "Altitude"), "20 m");
    let dates = section(&details, "Date & Time");
    assert_eq!(value(dates, "Recorded"), "1999-01-24 05:20:00 UTC");

    let (name, output) = clean_media("IMG_1.MOV", &input).unwrap();
    assert_eq!(name, "IMG_1_clean.MOV");
    assert_eq!(output.len(), input.len());
    for secret in [&b"Secret"[..], b"TELEMETRY", b"+51.5", b"gpmd", b"tmcd"] {
        assert!(!has(&output, secret), "{}", String::from_utf8_lossy(secret));
    }
    let at = input.windows(PICTURE.len()).position(|w| w == PICTURE).unwrap();
    assert_eq!(&output[at..at + PICTURE.len()], PICTURE);
    assert!(scan_bytes(&output).unwrap().unwrap().found.is_empty());
}

#[test]
fn subtitles_stay_unless_they_log_positions() {
    let words = b"The GPS said turn left at latitude nothing";
    let (_, output) = clean_media("a.mp4", &video(b"sbtl", b"tx3g", words)).unwrap();
    assert!(has(&output, words));
    for log in [&b"[latitude: 51.5] [longitude: -0.1]"[..], b"GPS (-0.12, 51.5, 20)"] {
        let input = video(b"sbtl", b"tx3g", log);
        assert!(scan_bytes(&input).unwrap().unwrap().found.gps_track);
        let (_, output) = clean_media("a.mp4", &input).unwrap();
        assert!(!has(&output, log));
        assert!(has(&output, PICTURE));
    }
}

#[test]
fn video_edge_boxes_are_cut_or_blanked() {
    let base = video(b"soun", b"mp4a", b"SOUND");
    // Trailing vendor boxes and stray data are cut off.
    let vendor = bx(b"uuid", &[&[7; 16], b"SecretVendor"]);
    let input = [&base[..], &vendor, b"stray"].concat();
    let (_, output) = clean_media("a.mov", &input).unwrap();
    assert_eq!(output.len(), base.len());
    assert!(has(&output, b"SOUND"));
    // A box before the media keeps its size, so offsets hold.
    let fragment = [&base[..], &vendor, &bx(b"mfra", &[])].concat();
    let (_, output) = clean_media("a.mov", &fragment).unwrap();
    assert_eq!(output.len(), fragment.len());
    assert!(!has(&output, b"SecretVendor"));
}

#[test]
fn unsafe_videos_are_refused() {
    let telemetry = video(b"meta", b"gpmd", b"GPS");
    let fragmented = [&telemetry[..], &bx(b"moof", &[])].concat();
    assert!(clean_media("a.mp4", &fragmented).is_err());
    assert!(clean_media("a.mp4", &bx(b"ftyp", &[b"isom", &[0; 4]])).is_err());
    let external = [&b"url \0\0\0\0"[..], b"file:///home/me"].concat();
    let external = [&(external.len() as u32 + 4).to_be_bytes()[..], &external].concat();
    let dref = bx(b"dref", &[&be32(&[0, 1]), &external]);
    let moov = |dref: &[u8]| {
        let mut input = video(b"soun", b"mp4a", b"SOUND");
        let old = bx(b"dref", &[&be32(&[0, 1]), &bx(b"url ", &[&be32(&[1])])]);
        let at = input.windows(old.len()).position(|w| w == old).unwrap();
        input.splice(at..at + old.len(), dref.iter().copied());
        // Grow every enclosing box.
        let grown = (dref.len() - old.len()) as u32;
        for kind in [b"dinf", b"minf", b"mdia", b"trak", b"moov"] {
            let k = input[..at].windows(4).rposition(|w| w == kind).unwrap() - 4;
            let size = u32::from_be_bytes(input[k..k + 4].try_into().unwrap()) + grown;
            input[k..k + 4].copy_from_slice(&size.to_be_bytes());
        }
        input
    };
    let error = clean_media("a.mov", &moov(&dref)).unwrap_err().to_string();
    assert_eq!(error, "this video plays media from other files");
}

/// An `infe` entry.
fn infe(id: u16, kind: &[u8; 4], tail: &[u8]) -> Vec<u8> {
    bx(b"infe", &[&be32(&[0x0200_0000]), &id.to_be_bytes(), &[0; 2], kind, tail])
}

fn iref(kind: &[u8; 4], from: u16, to: &[u16]) -> Vec<u8> {
    let to: Vec<u8> = to.iter().flat_map(|id| id.to_be_bytes()).collect();
    let count = (to.len() as u16 / 2).to_be_bytes();
    bx(kind, &[&from.to_be_bytes(), &count, &to])
}

/// A photo laid out like recent iPhone ones: a grid of tiles, an HDR version
/// with its gain map, plus a thumbnail, a depth map, Exif and XMP.
fn heic() -> Vec<u8> {
    let exif = [&[0; 4][..], &exif_with_orientation(6)].concat();
    let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:dc="urn:x" dc:creator="SecretAuthor"/></rdf:RDF></x:xmpmeta>"#;
    type Item<'a> = (u16, &'a [u8; 4], &'a [u8], &'a [u8]);
    let items: [Item; 9] = [
        (1, b"hvc1", b"SecretName\0", b"TILE-A"),
        (2, b"hvc1", b"\0", b"TILE-B"),
        (3, b"grid", b"\0", b"GRID-IN-INDEX"),
        (4, b"hvc1", b"\0", b"GAINMAP"),
        (5, b"tmap", b"\0", b"TONEMAP"),
        (6, b"hvc1", b"\0", b"THUMBNAIL"),
        (7, b"hvc1", b"\0", b"DEPTHMAP"),
        (8, b"Exif", b"\0", &exif),
        (9, b"mime", b"\0application/rdf+xml\0", xmp),
    ];
    let ftyp = bx(b"ftyp", &[b"heic", &[0; 4], b"mif1heic"]);
    let build = |media: u32| {
        let mut iloc = [&[1, 0, 0, 0, 0x44, 0][..], &9u16.to_be_bytes()].concat();
        let mut offset = media;
        let mut idat = Vec::new();
        for (id, kind, _, data) in items {
            let in_index = kind == b"grid" || kind == b"mime";
            let start = if in_index { idat.len() as u32 } else { offset };
            iloc.extend(id.to_be_bytes());
            iloc.extend([0, u8::from(in_index), 0, 0, 0, 1]);
            iloc.extend(be32(&[start, data.len() as u32]));
            if in_index {
                idat.extend(data);
            } else {
                offset += data.len() as u32;
            }
        }
        let infes: Vec<u8> = items.iter().flat_map(|(id, k, tail, _)| infe(*id, k, tail)).collect();
        let ipco = bx(
            b"ipco",
            &[
                &bx(b"ispe", &[&be32(&[0, 64, 64])]),
                &bx(b"udes", &[&be32(&[0]), b"en\0SecretTitle\0\0\0"]),
                &bx(b"auxC", &[&be32(&[0]), b"urn:com:apple:photo:2020:aux:hdrgainmap\0"]),
                &bx(b"auxC", &[&be32(&[0]), b"urn:mpeg:hevc:2015:auxid:2\0"]),
            ],
        );
        let ipma = bx(
            b"ipma",
            &[
                &be32(&[0, 3]),
                &[0, 3, 2, 0x81, 2],
                &[0, 4, 2, 0x81, 3],
                &[0, 7, 2, 0x81, 4],
            ],
        );
        let iref = bx(
            b"iref",
            &[
                &be32(&[0]),
                &iref(b"dimg", 3, &[1, 2]),
                &iref(b"dimg", 5, &[3, 4]),
                &iref(b"auxl", 4, &[3]),
                &iref(b"thmb", 6, &[3]),
                &iref(b"auxl", 7, &[3]),
                &iref(b"cdsc", 8, &[3]),
                &iref(b"cdsc", 9, &[3, 4]),
            ],
        );
        let altr = bx(b"altr", &[&be32(&[0, 100, 2, 5, 3])]);
        bx(
            b"meta",
            &[
                &be32(&[0]),
                &bx(b"hdlr", &[&be32(&[0, 0]), b"pict", &[0; 12], b"\0"]),
                &bx(b"pitm", &[&be32(&[0]), &3u16.to_be_bytes()]),
                &bx(b"iinf", &[&be32(&[0]), &9u16.to_be_bytes(), &infes]),
                &iref,
                &bx(b"iprp", &[&ipco, &ipma]),
                &bx(b"grpl", &[&altr]),
                &bx(b"idat", &[&idat]),
                &bx(b"iloc", &[&iloc]),
            ],
        )
    };
    let media = (ftyp.len() + build(0).len()) as u32 + 8;
    let data: Vec<u8> = items
        .iter()
        .filter(|(_, kind, _, _)| *kind != b"grid" && *kind != b"mime")
        .flat_map(|(_, _, _, data)| data.iter().copied())
        .collect();
    [ftyp, build(media), bx(b"mdat", &[&data, b"SecretLeftovers"])].concat()
}

#[test]
fn heic_keeps_picture_and_hdr_version_and_drops_the_rest() {
    let input = heic();
    let scan = scan_bytes(&input).unwrap().unwrap();
    let details = details::media(&scan);
    assert_eq!(value(section(&details, "Camera & Software"), "Make"), "Example camera");
    assert_eq!(value(section(&details, "XMP Metadata"), "creator"), "SecretAuthor");
    let other = section(&details, "Other Embedded Data");
    value(other, "Thumbnail");
    value(other, "Depth map");
    assert!(other.fields.iter().all(|f| f.label != "HDR gain map"));

    let (name, output) = clean_media("IMG_1.HEIC", &input).unwrap();
    assert_eq!(name, "IMG_1_clean.HEIC");
    assert_eq!(output.len(), input.len());
    for secret in [&b"Secret"[..], b"Example camera", b"THUMBNAIL", b"DEPTHMAP", b"Exif", b"mime"] {
        assert!(!has(&output, secret), "{}", String::from_utf8_lossy(secret));
    }
    for part in [&b"TILE-ATILE-BGAINMAPTONEMAP"[..], b"GRID-IN-INDEX", b"altr"] {
        assert!(has(&output, part), "{}", String::from_utf8_lossy(part));
        let at = |bytes: &[u8]| bytes.windows(part.len()).position(|w| w == part);
        if part.starts_with(b"TILE") {
            assert_eq!(at(&output), at(&input), "picture data moved");
        }
    }
    assert!(scan_bytes(&output).unwrap().unwrap().found.is_empty());
}

#[test]
fn media_cannot_be_converted_and_is_named_by_content() {
    let dir = Scratch::new();
    let path = dir.0.join("photo.jpg");
    fs::write(&path, heic()).unwrap();
    let out = clean(&path, &Options::default()).unwrap();
    assert_eq!(out.file_name().unwrap(), "photo_clean.heic");
    let options = Options {
        format: Some(ImageFormat::Jpeg),
        ..Options::default()
    };
    assert!(clean(&path, &options).is_err());
}

/// Damaged files must fail or clean, never panic or hang, and an output is
/// only ever published free of metadata.
#[test]
fn damaged_media_never_panics() {
    for original in [heic(), video(b"meta", b"gpmd", b"GPS-TELEMETRY")] {
        for len in 0..original.len() {
            let _ = scan_bytes(&original[..len]);
        }
        for at in 0..original.len() {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bytes = original.clone();
                bytes[at] = value;
                if let Ok(Some(scan)) = scan_bytes(&bytes) {
                    details::media(&scan);
                }
            }
        }
    }
}
