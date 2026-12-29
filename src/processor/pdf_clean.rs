use super::{Error, Result, image_clean};
use image::ImageFormat;
use lopdf::{Dictionary, Document, Object, Stream, dictionary};
use std::{collections::HashSet, io};

/// Most that one embedded photo may unpack to, so a crafted file can't exhaust memory.
const MAX_JPEG: usize = 256 * 1024 * 1024;

/// Annotations are comments, highlights, stamps, links and form fields. Their
/// `Type` is optional, but `Rect` and `Subtype` are not.
pub(super) fn is_annotation(dict: &Dictionary) -> bool {
    match dict.get(b"Type") {
        Ok(kind) => kind.as_name().ok() == Some(b"Annot"),
        Err(_) => dict.has(b"Rect") && dict.has(b"Subtype"),
    }
}

/// Whether an annotation's `T` is its author. In form fields it is the field
/// name, and in media annotations a title that actions refer to.
pub(super) fn title_is_author(annotation: &Dictionary) -> bool {
    !matches!(
        annotation.get(b"Subtype").and_then(Object::as_name),
        Ok(b"Widget" | b"Screen" | b"Movie")
    )
}

/// A value, or the items of an array, with references followed.
fn items(doc: &Document, dict: &Dictionary, key: &[u8]) -> Vec<Object> {
    let follow = |object| doc.dereference(object).map(|(_, o)| o.clone()).ok();
    match dict.get(key).ok().and_then(follow) {
        Some(Object::Array(array)) => array
            .iter()
            .map(|o| follow(o).unwrap_or(Object::Null))
            .collect(),
        Some(object) => vec![object],
        None => Vec::new(),
    }
}

/// The JPEG file inside an image stream, or `None` for any other stream. The
/// JPEG may be wrapped in further filters, such as Flate or ASCII85.
pub(super) fn embedded_jpeg(doc: &Document, stream: &Stream) -> Result<Option<Vec<u8>>> {
    let mut filters = items(doc, &stream.dict, b"Filter");
    let last = filters.pop();
    if last.as_ref().and_then(|f| f.as_name().ok()) != Some(b"DCTDecode") {
        return Ok(None);
    }
    if filters.is_empty() {
        return Ok(Some(stream.content.clone()));
    }
    let outer = Stream::new(
        dictionary! {"Filter" => filters, "DecodeParms" => items(doc, &stream.dict, b"DecodeParms")},
        stream.content.clone(),
    );
    Ok(Some(outer.decompressed_content_with_limit(MAX_JPEG)?))
}

/// Strips a photo inside a PDF. PDF viewers accept a JPEG whose end marker is
/// missing, so one is added before giving up.
fn strip_jpeg(jpeg: &[u8]) -> Result<Vec<u8>> {
    image_clean::strip(jpeg.to_vec(), ImageFormat::Jpeg)
        .or_else(|_| image_clean::strip([jpeg, &[0xff, 0xd9]].concat(), ImageFormat::Jpeg))
        .map_err(|_| {
            Error::Invalid("a photo in this PDF is damaged, so its metadata cannot be removed")
        })
}

fn clean_photos(doc: &mut Document) -> Result<()> {
    let mut cleaned = Vec::new();
    for (&id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if let Some(jpeg) = embedded_jpeg(doc, stream)? {
            let stripped = strip_jpeg(&jpeg)?;
            if stripped != jpeg {
                // Only the JPEG's own filter and its parameters still apply.
                let mut parms = items(doc, &stream.dict, b"DecodeParms");
                let filters = items(doc, &stream.dict, b"Filter").len();
                let parms = (parms.len() == filters).then(|| parms.pop()).flatten();
                cleaned.push((id, stripped, parms));
            }
        }
    }
    for (id, jpeg, parms) in cleaned {
        let stream = doc.get_object_mut(id)?.as_stream_mut()?;
        stream.set_plain_content(jpeg);
        stream.dict.set("Filter", "DCTDecode");
        if let Some(parms @ Object::Dictionary(_)) = parms {
            stream.dict.set("DecodeParms", parms);
        }
    }
    Ok(())
}

fn load(input: &[u8]) -> Result<Document> {
    let mut doc = Document::load_mem(input)?;
    doc.catalog()?;
    if doc.was_encrypted() || doc.is_encrypted() {
        return Err(Error::Invalid("encrypted PDF is unsupported"));
    }
    // An XMP stream or Info dictionary may have additional references outside
    // the standard Metadata and Info entries. Drop those aliases before pruning.
    let mut private_ids: HashSet<_> = doc
        .objects
        .iter()
        .filter(|(_, object)| object.type_name().ok() == Some(b"Metadata"))
        .map(|(&id, _)| id)
        .collect();
    if let Some(Object::Reference(id)) = doc.trailer.remove(b"Info") {
        private_ids.insert(id);
    }
    doc.trailer.remove(b"ID");
    doc.traverse_objects(|object| {
        if let Object::Reference(id) = object {
            if private_ids.contains(id) {
                *object = Object::Null;
            }
            return;
        }
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => return,
        };
        dict.remove(b"Metadata");
        // Application private data (Illustrator can store the whole original
        // document here) and the modification dates that accompany it.
        dict.remove(b"PieceInfo");
        dict.remove(b"LastModified");
        if is_annotation(dict) {
            dict.remove(b"M");
            dict.remove(b"CreationDate");
            if title_is_author(dict) {
                dict.remove(b"T");
            }
        }
    });
    doc.prune_objects();
    clean_photos(&mut doc)?;
    Ok(doc)
}

fn save(mut doc: Document) -> Result<Vec<u8>> {
    // Object streams require PDF 1.5 or newer.
    if doc.version.as_str() < "1.5" {
        doc.version = "1.5".into();
    }
    let mut bytes = Vec::new();
    doc.save_modern(&mut bytes)?;
    Ok(bytes)
}

pub fn clean(input: &[u8]) -> Result<Vec<u8>> {
    save(load(input)?)
}

pub fn merge(inputs: impl IntoIterator<Item = io::Result<Vec<u8>>>) -> Result<Vec<u8>> {
    let mut merged = Document::with_version("1.7");
    let pages = merged.new_object_id();
    let mut kids = Vec::new();
    let mut count = 0i64;
    for input in inputs {
        let mut doc = load(&input?)?;
        doc.renumber_objects_with(merged.max_id + 1);
        let root = doc.catalog()?.get(b"Pages")?.as_reference()?;
        let page_count = doc.get_pages().len();
        if page_count == 0 {
            return Err(Error::Invalid("cannot merge an empty page tree"));
        }
        // Keep each original page tree intact, including inherited resources and boxes.
        doc.get_dictionary_mut(root)?.set("Parent", pages);
        kids.push(Object::Reference(root));
        count += page_count as i64;
        merged.max_id = doc.max_id;
        merged.objects.append(&mut doc.objects);
    }
    if kids.is_empty() {
        return Err(Error::Invalid("no PDFs supplied"));
    }
    merged.objects.insert(
        pages,
        dictionary! {"Type" => "Pages", "Kids" => kids, "Count" => count}.into(),
    );
    let catalog = merged.add_object(dictionary! {"Type" => "Catalog", "Pages" => pages});
    merged.trailer.set("Root", catalog);
    merged.prune_objects();
    save(merged)
}
