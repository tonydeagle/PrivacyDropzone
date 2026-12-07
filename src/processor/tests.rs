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
    let page = doc.add_object(dictionary!{"Type"=>"Page","Parent"=>pages,"Metadata"=>meta,"Label"=>Object::string_literal(label)});
    doc.objects.insert(pages,dictionary!{"Type"=>"Pages","Count"=>1,"Kids"=>vec![page.into()],"MediaBox"=>vec![0.into(),0.into(),100.into(),100.into()]}.into());
    let root = doc
        .add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages,"Metadata"=>meta,"Alias"=>meta});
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
