use super::{Error, Result};
use lopdf::{Document, Object, dictionary};
use std::{collections::HashSet, io};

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
    });
    doc.prune_objects();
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
