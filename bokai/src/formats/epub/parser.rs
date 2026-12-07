//! EPUB parsing utilities (container.xml, OPF, NCX, nav document)

use std::collections::HashMap;
use std::io;

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::model::{
    CollectionInfo, Contributor, Landmark, LandmarkType, Metadata, OrientationLock, TocEntry,
};

/// Parsed OPF package data.
pub struct OpfData {
    pub metadata: Metadata,
    /// The `<package version>` string as declared (`"3.0"`, `"2.0"`, …); empty when absent.
    pub version: String,
    /// Maps manifest id -> (href, media_type)
    pub manifest: HashMap<String, (String, String)>,
    pub spine_ids: Vec<String>,
    /// Maps spine idref -> its `properties` attribute, for each idref declaring one.
    pub spine_properties: HashMap<String, String>,
    pub ncx_href: Option<String>,
    /// EPUB 3 nav document href (has properties="nav")
    pub nav_href: Option<String>,
    /// The `<dc:identifier>` that `<package unique-identifier>` names, else `metadata.identifier`.
    pub unique_identifier: Option<String>,
}

/// Parse META-INF/container.xml to find the OPF path.
pub fn parse_container_xml(bytes: &[u8]) -> io::Result<String> {
    let content = String::from_utf8(strip_bom(bytes).to_vec())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut reader = Reader::from_str(&content);
    reader.config_mut().trim_text(true);

    loop {
        match reader.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref() == b"rootfile" => {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"full-path" {
                        return String::from_utf8(attr.value.to_vec())
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "No rootfile found in container.xml",
    ))
}

/// Types of metadata elements that can have refinements applied.
#[derive(Debug, Clone)]
enum MetaElement {
    Title,
    /// Index into `metadata.creators`.
    Creator(usize),
    /// Index into `metadata.contributors`.
    Contributor(usize),
    Collection,
}

/// A refinement from an EPUB3 meta element.
#[derive(Debug)]
struct Refinement {
    /// ID of the element being refined (without #)
    refines: String,
    /// Property name (role, file-as, collection-type, group-position)
    property: String,
    /// The value
    value: String,
}

/// The image item whose manifest id is `cover`, `cover-image` or `coverimage`, any case.
fn fallback_cover_by_id(manifest: &HashMap<String, ManifestItem>) -> Option<&ManifestItem> {
    manifest.iter().find_map(|(id, item)| {
        let id = id.to_ascii_lowercase();
        (matches!(id.as_str(), "cover" | "cover-image" | "coverimage")
            && item.media_type.starts_with("image/"))
        .then_some(item)
    })
}

/// Parse OPF package document.
pub fn parse_opf(content: &str) -> io::Result<OpfData> {
    // Text is trimmed once per element, keeping the spaces beside an entity reference.
    let mut reader = Reader::from_str(content);

    let mut metadata = Metadata::default();
    let mut manifest: HashMap<String, ManifestItem> = HashMap::new();
    let mut spine_ids: Vec<String> = Vec::new();
    let mut spine_properties: HashMap<String, String> = HashMap::new();
    let mut toc_id: Option<String> = None;
    let mut epub2_cover_id: Option<String> = None;

    // Track elements with IDs for refinement linking
    let mut element_ids: HashMap<String, MetaElement> = HashMap::new();
    // Collect refinements to apply after parsing
    let mut refinements: Vec<Refinement> = Vec::new();

    let mut in_metadata = false;
    let mut current_element: Option<String> = None;
    let mut current_element_id: Option<String> = None;
    let mut version = String::new();
    // `<package unique-identifier="…">` names which `<dc:identifier>` is the
    // book's; `identifiers_by_id` keys each identifier by its own `id`.
    let mut unique_identifier_ref: Option<String> = None;
    let mut identifiers_by_id: HashMap<String, String> = HashMap::new();
    // `scheme` of the open `<dc:identifier>`; `ASIN` and `MOBI-ASIN` route to `metadata.asin`.
    let mut current_identifier_scheme: Option<String> = None;
    // `file-as` of the open `<dc:title>` / `<dc:creator>` / `<dc:contributor>`, and
    // the `role` of either credit, applied at its close.
    let mut current_file_as: Option<String> = None;
    let mut current_role: Option<String> = None;
    // `opf:event` of the open `<dc:date>`, and the rank of `metadata.date`.
    let mut current_date_event: Option<String> = None;
    let mut date_rank: Option<u8> = None;
    let mut buf_text = String::new();

    // The open `<meta>` whose value is its text.
    let mut in_meta = false;
    let mut meta_property: Option<String> = None;
    let mut meta_refines: Option<String> = None;
    let mut meta_id: Option<String> = None;

    loop {
        let event = reader.read_event();
        if let Ok(Event::Start(e) | Event::Empty(e)) = &event {
            let name = e.name();
            let local = local_name(name.as_ref());

            match local {
                b"item" => {
                    let mut id = String::new();
                    let mut href = String::new();
                    let mut media_type = String::new();
                    let mut properties: Option<String> = None;

                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"id" => {
                                id = String::from_utf8(attr.value.to_vec())
                                    .map_err(io::Error::other)?
                            }
                            b"href" => {
                                href = String::from_utf8(attr.value.to_vec())
                                    .map_err(io::Error::other)?
                            }
                            b"media-type" => {
                                media_type = String::from_utf8(attr.value.to_vec())
                                    .map_err(io::Error::other)?
                            }
                            b"properties" => {
                                properties = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                )
                            }
                            _ => {}
                        }
                    }

                    if !id.is_empty() {
                        manifest.insert(
                            id,
                            ManifestItem {
                                href,
                                media_type,
                                properties,
                            },
                        );
                    }
                }
                b"itemref" => {
                    let mut idref: Option<String> = None;
                    let mut props: Option<String> = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"idref" => {
                                idref = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                            b"properties" => {
                                props = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                            _ => {}
                        }
                    }
                    if let Some(idref) = idref {
                        if let Some(props) = props {
                            spine_properties.insert(idref.clone(), props);
                        }
                        spine_ids.push(idref);
                    }
                }
                b"meta" if in_metadata => {
                    // Attribute-form meta: `name`/`content` and `property`/`content`.
                    let mut is_cover = false;
                    let mut cover_id = String::new();
                    let mut property: Option<String> = None;
                    let mut refines: Option<String> = None;
                    let mut content: Option<String> = None;
                    let mut elem_id: Option<String> = None;
                    let mut meta_name: Option<String> = None;

                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"name" => {
                                let val = String::from_utf8(attr.value.to_vec())
                                    .map_err(io::Error::other)?;
                                if val == "cover" {
                                    is_cover = true;
                                }
                                meta_name = Some(val);
                            }
                            b"content" => {
                                let val = String::from_utf8(attr.value.to_vec())
                                    .map_err(io::Error::other)?;
                                cover_id = val.clone();
                                content = Some(val);
                            }
                            b"property" => {
                                property = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                            b"refines" => {
                                refines = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                            b"id" => {
                                elem_id = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                            _ => {}
                        }
                    }

                    if is_cover && !cover_id.is_empty() {
                        epub2_cover_id = Some(cover_id);
                    }

                    // `<meta name>` hints: `primary-writing-mode`,
                    // `fixed-layout`, `book-type`, `original-resolution`,
                    // `orientation-lock`.
                    if let Some(name) = meta_name.as_deref() {
                        let val = content.as_deref().map(str::trim).filter(|v| !v.is_empty());
                        match name {
                            "primary-writing-mode" => {
                                if let Some(v) = val {
                                    metadata.primary_writing_mode = Some(v.to_string());
                                }
                            }
                            "fixed-layout" => {
                                if let Some(v) = val {
                                    metadata.fixed_layout = v.eq_ignore_ascii_case("true");
                                }
                            }
                            "book-type" => {
                                metadata.book_type = val.map(str::to_string);
                            }
                            "original-resolution" => {
                                if let Some(vp) = val.and_then(parse_viewport) {
                                    metadata.default_viewport = Some(vp);
                                }
                            }
                            "orientation-lock" => {
                                if let Some(lock) = val.and_then(OrientationLock::parse) {
                                    metadata.orientation_lock = Some(lock);
                                }
                            }
                            _ => {}
                        }
                    }

                    // A refinement where `refines` is set, else a top-level property.
                    if let Some(ref prop) = property {
                        if let Some(ref r) = refines {
                            let refines_id = r.strip_prefix('#').unwrap_or(r).to_string();
                            if let Some(val) = content {
                                refinements.push(Refinement {
                                    refines: refines_id,
                                    property: prop.clone(),
                                    value: val,
                                });
                            }
                        } else if let Some(ref val) = content {
                            handle_meta_property(
                                prop,
                                val,
                                &mut metadata,
                                &mut element_ids,
                                elem_id.as_deref(),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        match event {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());

                match local {
                    b"package" => {
                        for attr in e.attributes().flatten() {
                            match attr.key.as_ref() {
                                b"unique-identifier" => {
                                    unique_identifier_ref =
                                        Some(String::from_utf8_lossy(&attr.value).to_string());
                                }
                                b"version" => {
                                    version = String::from_utf8_lossy(&attr.value).to_string();
                                }
                                _ => {}
                            }
                        }
                    }
                    b"metadata" => in_metadata = true,
                    b"title" | b"creator" | b"language" | b"identifier" | b"publisher"
                    | b"description" | b"subject" | b"date" | b"rights" | b"contributor"
                        if in_metadata =>
                    {
                        current_element = Some(String::from_utf8_lossy(local).to_string());
                        buf_text.clear();
                        // The `id` attribute, plus `opf:scheme` / `scheme` on `<dc:identifier>`: an
                        // `opf:scheme="ASIN"` identifier routes into `Metadata::asin`.
                        current_element_id = None;
                        current_identifier_scheme = None;
                        current_file_as = None;
                        current_role = None;
                        current_date_event = None;
                        let credit = local == b"creator" || local == b"contributor";
                        for attr in e.attributes().flatten() {
                            let key = attr.key.as_ref();
                            if key == b"id" {
                                current_element_id = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            } else if local == b"date" && local_name(key) == b"event" {
                                current_date_event = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            } else if local == b"identifier" && local_name(key) == b"scheme" {
                                current_identifier_scheme = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            } else if (local == b"title" || credit) && local_name(key) == b"file-as"
                            {
                                current_file_as = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            } else if credit && local_name(key) == b"role" {
                                current_role = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                        }
                    }
                    b"meta" if in_metadata => {
                        // A `<meta>` valued by its text, read at its close.
                        in_meta = true;
                        buf_text.clear();
                        meta_property = None;
                        meta_refines = None;
                        meta_id = None;

                        for attr in e.attributes().flatten() {
                            match attr.key.as_ref() {
                                b"property" => {
                                    meta_property = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                b"refines" => {
                                    meta_refines = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                b"id" => {
                                    meta_id = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    b"spine" => {
                        for attr in e.attributes().flatten() {
                            match attr.key.as_ref() {
                                b"toc" => {
                                    toc_id = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                b"page-progression-direction" => {
                                    metadata.page_progression_direction = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if current_element.is_some() || in_meta => {
                buf_text.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::GeneralRef(e)) if current_element.is_some() || in_meta => {
                let entity = String::from_utf8_lossy(e.as_ref());
                if let Some(resolved) = resolve_entity(&entity) {
                    buf_text.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());

                if local == b"metadata" {
                    in_metadata = false;
                }

                if local == b"meta" && in_meta {
                    // Handle EPUB3 meta element with text content
                    if let Some(ref prop) = meta_property {
                        let value = crate::util::trim_markup_space(&buf_text).to_string();
                        if !value.is_empty() {
                            if let Some(ref r) = meta_refines {
                                let refines_id = r.strip_prefix('#').unwrap_or(r).to_string();
                                refinements.push(Refinement {
                                    refines: refines_id,
                                    property: prop.clone(),
                                    value,
                                });
                            } else {
                                handle_meta_property(
                                    prop,
                                    &value,
                                    &mut metadata,
                                    &mut element_ids,
                                    meta_id.as_deref(),
                                );
                            }
                        }
                    }
                    in_meta = false;
                    meta_property = None;
                    meta_refines = None;
                    meta_id = None;
                    buf_text.clear();
                }

                if let Some(ref elem) = current_element {
                    let text = crate::util::trim_markup_space(&buf_text).to_string();
                    match elem.as_str() {
                        "title" => {
                            if metadata.title.is_empty() {
                                metadata.title = text;
                            }
                            if let Some(ref id) = current_element_id {
                                element_ids.insert(id.clone(), MetaElement::Title);
                            }
                            if let Some(file_as) = current_file_as.take()
                                && metadata.title_sort.is_none()
                            {
                                metadata.title_sort = Some(file_as);
                            }
                        }
                        "creator" | "contributor" => {
                            let mut credit = Contributor {
                                file_as: current_file_as.take(),
                                ..Contributor::named(text)
                            };
                            if let Some(role) = current_role.take() {
                                add_role(&mut credit, &role);
                            }
                            let (list, element): (_, fn(usize) -> MetaElement) =
                                if elem == "creator" {
                                    (&mut metadata.creators, MetaElement::Creator)
                                } else {
                                    (&mut metadata.contributors, MetaElement::Contributor)
                                };
                            if let Some(ref id) = current_element_id {
                                element_ids.insert(id.clone(), element(list.len()));
                            }
                            list.push(credit);
                        }
                        "language" => metadata.language = text,
                        "identifier" => {
                            // `is_asin` (scheme `ASIN` / `MOBI-ASIN`, or id `asin`) routes
                            // to `metadata.asin`; `metadata.identifier` takes the first other.
                            let is_asin = current_identifier_scheme.as_deref().is_some_and(|s| {
                                s.eq_ignore_ascii_case("ASIN")
                                    || s.eq_ignore_ascii_case("MOBI-ASIN")
                            }) || current_element_id
                                .as_deref()
                                .is_some_and(|id| id.eq_ignore_ascii_case("asin"));
                            if let Some(ref id) = current_element_id {
                                identifiers_by_id.insert(id.clone(), text.clone());
                            }
                            if is_asin {
                                if metadata.asin.is_none() && !text.is_empty() {
                                    metadata.asin = Some(text);
                                }
                            } else if metadata.identifier.is_empty() {
                                metadata.identifier = text;
                            }
                        }
                        "publisher" => metadata.publisher = Some(text),
                        "description" => metadata.description = Some(text),
                        "subject" => metadata.subjects.push(text),
                        "date" => {
                            let rank = publication_date_rank(current_date_event.take().as_deref());
                            if let Some(rank) = rank
                                && !text.is_empty()
                                && date_rank.is_none_or(|kept| rank < kept)
                            {
                                metadata.date = Some(text);
                                date_rank = Some(rank);
                            }
                        }
                        "rights" => metadata.rights = Some(text),
                        _ => {}
                    }
                    current_element = None;
                    current_element_id = None;
                    current_identifier_scheme = None;
                    buf_text.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    // Apply refinements to their target elements
    apply_refinements(&mut metadata, &element_ids, &refinements);

    // Detect cover image (EPUB3 property takes priority)
    let epub3_cover = manifest.values().find(|item| {
        item.properties
            .as_ref()
            .is_some_and(|props| props.split_ascii_whitespace().any(|p| p == "cover-image"))
    });

    if let Some(cover_item) = epub3_cover {
        metadata.cover_image = Some(cover_item.href.clone());
    } else if let Some(cover_id) = epub2_cover_id
        && let Some(item) = manifest.get(&cover_id)
    {
        metadata.cover_image = Some(item.href.clone());
    } else if let Some(item) = fallback_cover_by_id(&manifest) {
        metadata.cover_image = Some(item.href.clone());
    }

    // Detect EPUB3 nav document (properties="nav")
    let nav_href = manifest
        .values()
        .find(|item| {
            item.properties
                .as_ref()
                .is_some_and(|props| props.split_ascii_whitespace().any(|p| p == "nav"))
        })
        .map(|item| item.href.clone());

    // Convert manifest to simple map
    let manifest_simple: HashMap<String, (String, String)> = manifest
        .into_iter()
        .map(|(id, item)| (id, (item.href, item.media_type)))
        .collect();

    // Resolve NCX href
    let ncx_href = toc_id.and_then(|id| manifest_simple.get(&id).map(|(href, _)| href.clone()));

    // The identifier `<package unique-identifier>` names, else `metadata.identifier`.
    let unique_identifier = unique_identifier_ref
        .and_then(|id| identifiers_by_id.get(&id).cloned())
        .or_else(|| Some(metadata.identifier.clone()).filter(|s| !s.is_empty()));

    // A package identified only by an ASIN keeps it as its identifier too.
    if metadata.identifier.is_empty() {
        metadata.identifier = unique_identifier
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| metadata.asin.clone())
            .unwrap_or_default();
    }

    Ok(OpfData {
        metadata,
        version,
        manifest: manifest_simple,
        spine_ids,
        spine_properties,
        ncx_href,
        nav_href,
        unique_identifier,
    })
}

/// How strongly a `<dc:date>` with this `opf:event` names the publication date:
/// `0` `publication`, `1` none or `original-publication`, `2` a creation date,
/// `None` any other event (`modification`, …); the lowest wins, the first on ties.
pub(crate) fn publication_date_rank(event: Option<&str>) -> Option<u8> {
    match event.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("publication") => Some(0),
        None | Some("original-publication") => Some(1),
        Some("creation" | "epub-creation") => Some(2),
        Some(_) => None,
    }
}

/// Parse a viewport stated as `WxH` or `width=W, height=H`.
fn parse_viewport(value: &str) -> Option<(u32, u32)> {
    let v = value.trim();
    if let Some((w, h)) = v.split_once('x').or_else(|| v.split_once('X'))
        && let (Ok(w), Ok(h)) = (w.trim().parse(), h.trim().parse())
    {
        return Some((w, h));
    }
    let mut width = None;
    let mut height = None;
    for part in v.split(',') {
        if let Some((k, val)) = part.split_once('=') {
            match k.trim() {
                "width" => width = val.trim().parse().ok(),
                "height" => height = val.trim().parse().ok(),
                _ => {}
            }
        }
    }
    match (width, height) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    }
}

/// Handle a top-level meta property (no refines attribute).
fn handle_meta_property(
    property: &str,
    value: &str,
    metadata: &mut Metadata,
    element_ids: &mut HashMap<String, MetaElement>,
    elem_id: Option<&str>,
) {
    // `property` matches here on its full namespaced name.
    match property {
        "rendition:layout" => {
            metadata.fixed_layout = value.trim() == "pre-paginated";
            return;
        }
        "rendition:spread" => {
            metadata.rendition_spread = Some(value.trim().to_string());
            return;
        }
        "rendition:orientation" => {
            if let Some(lock) = OrientationLock::parse(value) {
                metadata.orientation_lock = Some(lock);
            }
            return;
        }
        "fixed-layout-jp:viewport" | "viewport" => {
            if let Some(vp) = parse_viewport(value) {
                metadata.default_viewport = Some(vp);
            }
            return;
        }
        _ => {}
    }

    // Strip namespace prefix if present (e.g., "dcterms:modified" -> "modified")
    let prop_local = property.rsplit(':').next().unwrap_or(property);

    match prop_local {
        "modified" => {
            metadata.modified_date = Some(value.to_string());
        }
        "belongs-to-collection" => {
            // Initialize collection if not present
            if metadata.collection.is_none() {
                metadata.collection = Some(CollectionInfo {
                    name: value.to_string(),
                    collection_type: None,
                    position: None,
                });
            } else if let Some(ref mut coll) = metadata.collection {
                coll.name = value.to_string();
            }
            // Track the collection element ID for refinements
            if let Some(id) = elem_id {
                element_ids.insert(id.to_string(), MetaElement::Collection);
            }
        }
        _ => {}
    }
}

/// Add `role`, trimmed, to the credit's roles unless it is blank or among them.
fn add_role(credit: &mut Contributor, role: &str) {
    let role = role.trim();
    if !role.is_empty() && !credit.has_role(role) {
        credit.roles.push(role.to_string());
    }
}

/// Apply collected refinements to their target elements.
fn apply_refinements(
    metadata: &mut Metadata,
    element_ids: &HashMap<String, MetaElement>,
    refinements: &[Refinement],
) {
    for refinement in refinements {
        let prop_local = refinement
            .property
            .rsplit(':')
            .next()
            .unwrap_or(&refinement.property);

        if let Some(elem) = element_ids.get(&refinement.refines) {
            match elem {
                MetaElement::Title => {
                    if prop_local == "file-as" {
                        metadata.title_sort = Some(refinement.value.clone());
                    }
                }
                MetaElement::Creator(index) | MetaElement::Contributor(index) => {
                    let list = if matches!(elem, MetaElement::Creator(_)) {
                        &mut metadata.creators
                    } else {
                        &mut metadata.contributors
                    };
                    let Some(credit) = list.get_mut(*index) else {
                        continue;
                    };
                    match prop_local {
                        "role" => add_role(credit, &refinement.value),
                        "file-as" => credit.file_as = Some(refinement.value.clone()),
                        _ => {}
                    }
                }
                MetaElement::Collection => {
                    if let Some(ref mut coll) = metadata.collection {
                        match prop_local {
                            "collection-type" => {
                                coll.collection_type = Some(refinement.value.clone());
                            }
                            "group-position" => {
                                coll.position = refinement.value.parse().ok();
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

/// Parse NCX table of contents.
pub fn parse_ncx(content: &str) -> io::Result<Vec<TocEntry>> {
    // Labels are trimmed whole, keeping the spaces beside an entity reference.
    let mut reader = Reader::from_str(content);
    // `check_end_names` off: a title containing `<` parses.
    reader.config_mut().check_end_names = false;

    struct NavPointState {
        children: Vec<TocEntry>,
        text: Option<String>,
        src: Option<String>,
        play_order: Option<usize>,
    }

    let mut stack: Vec<NavPointState> = vec![NavPointState {
        children: Vec::new(),
        text: None,
        src: None,
        play_order: None,
    }];
    let mut in_text = false;

    loop {
        let event = reader.read_event();
        if let Ok(Event::Start(e) | Event::Empty(e)) = &event {
            let name = e.name();
            let local = local_name(name.as_ref());
            if local == b"content" {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"src"
                        && let Some(state) = stack.last_mut()
                    {
                        state.src =
                            Some(String::from_utf8(attr.value.to_vec()).map_err(io::Error::other)?);
                    }
                }
            }
        }
        match event {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"navPoint" => {
                        let mut play_order = None;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"playOrder"
                                && let Ok(order_str) = String::from_utf8(attr.value.to_vec())
                            {
                                play_order = order_str.parse().ok();
                            }
                        }
                        stack.push(NavPointState {
                            children: Vec::new(),
                            text: None,
                            src: None,
                            play_order,
                        });
                    }
                    b"text" => in_text = true,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text && let Some(state) = stack.last_mut() {
                    let raw = String::from_utf8_lossy(e.as_ref());
                    match &mut state.text {
                        Some(existing) => existing.push_str(&raw),
                        None => state.text = Some(raw.into_owned()),
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_text && let Some(state) = stack.last_mut() {
                    let entity = String::from_utf8_lossy(e.as_ref());
                    if let Some(resolved) = resolve_entity(&entity) {
                        match &mut state.text {
                            Some(existing) => existing.push_str(&resolved),
                            None => state.text = Some(resolved),
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"text" => in_text = false,
                    b"navPoint" => {
                        if let Some(state) = stack.pop()
                            && let (Some(text), Some(src)) = (state.text, state.src)
                        {
                            let mut entry =
                                TocEntry::new(crate::util::trim_markup_space(&text), src);
                            entry.children = state.children;
                            entry.play_order = state.play_order;

                            if let Some(parent) = stack.last_mut() {
                                parent.children.push(entry);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Ok(stack.pop().map(|s| s.children).unwrap_or_default())
}

/// Parse the page-list from an NCX `<pageList>`. Each `<pageTarget>` gives one
/// flat entry — `navLabel/text` its title, `content/@src` its href; a
/// `navLabel` directly under `<pageList>` gives none.
pub fn parse_ncx_page_list(content: &str) -> io::Result<Vec<TocEntry>> {
    // Labels are trimmed whole, keeping the spaces beside an entity reference.
    let mut reader = Reader::from_str(content);
    // `check_end_names` off: a label containing `<` parses.
    reader.config_mut().check_end_names = false;

    // Fields of the open `<pageTarget>`; `None` outside one.
    struct PageTarget {
        text: Option<String>,
        src: Option<String>,
    }

    let mut entries: Vec<TocEntry> = Vec::new();
    let mut target: Option<PageTarget> = None;
    let mut in_page_list = false;
    let mut in_text = false;
    let mut play_order: usize = 0;

    loop {
        let event = reader.read_event();
        if let Ok(Event::Start(e) | Event::Empty(e)) = &event {
            let name = e.name();
            if local_name(name.as_ref()) == b"content"
                && let Some(state) = target.as_mut()
            {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"src" {
                        state.src =
                            Some(String::from_utf8(attr.value.to_vec()).map_err(io::Error::other)?);
                    }
                }
            }
        }
        match event {
            Ok(Event::Start(e)) => {
                let name = e.name();
                match local_name(name.as_ref()) {
                    b"pageList" => in_page_list = true,
                    b"pageTarget" if in_page_list => {
                        target = Some(PageTarget {
                            text: None,
                            src: None,
                        });
                    }
                    b"text" => in_text = true,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text && let Some(state) = target.as_mut() {
                    let raw = String::from_utf8_lossy(e.as_ref());
                    match &mut state.text {
                        Some(existing) => existing.push_str(&raw),
                        None => state.text = Some(raw.into_owned()),
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_text
                    && let Some(state) = target.as_mut()
                    && let Some(resolved) = resolve_entity(&String::from_utf8_lossy(e.as_ref()))
                {
                    match &mut state.text {
                        Some(existing) => existing.push_str(&resolved),
                        None => state.text = Some(resolved),
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                match local_name(name.as_ref()) {
                    b"text" => in_text = false,
                    b"pageTarget" => {
                        if let Some(state) = target.take()
                            && let (Some(text), Some(src)) = (state.text, state.src)
                        {
                            play_order += 1;
                            let mut entry =
                                TocEntry::new(crate::util::trim_markup_space(&text), src);
                            entry.play_order = Some(play_order);
                            entries.push(entry);
                        }
                    }
                    b"pageList" => in_page_list = false,
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Ok(entries)
}

/// Parse the TOC from an EPUB 3 nav document.
pub fn parse_nav_toc(content: &str) -> io::Result<Vec<TocEntry>> {
    parse_nav_ol(content, "toc")
}

/// Parse the page-list from an EPUB 3 nav document.
pub fn parse_nav_page_list(content: &str) -> io::Result<Vec<TocEntry>> {
    parse_nav_ol(content, "page-list")
}

/// The `<ol>` tree of the `<nav>` whose `epub:type` holds `wanted_type`, for
/// [`parse_nav_toc`] and [`parse_nav_page_list`].
fn parse_nav_ol(content: &str, wanted_type: &str) -> io::Result<Vec<TocEntry>> {
    // Labels are trimmed whole, keeping the spaces beside an entity or a child element.
    let mut reader = Reader::from_str(content);
    // `check_end_names` off: link text containing `<` parses.
    reader.config_mut().check_end_names = false;

    // `nav_depth` counts the `<nav>` elements open from the wanted one inward.
    let mut in_wanted_nav = false;
    let mut nav_depth = 0u32;

    // One frame per open `<li>`; `</li>` folds it into its parent's `children`.
    struct ListItem {
        href: Option<String>,
        label: String,
        children: Vec<TocEntry>,
    }
    let mut root_children: Vec<TocEntry> = Vec::new();
    let mut stack: Vec<ListItem> = Vec::new();
    let mut in_anchor_at_depth: Option<usize> = None; // stack depth where the open <a> sits
    let mut play_order: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"nav" => {
                        // Enter the nav whose `epub:type` holds `wanted_type`.
                        let mut is_wanted = false;
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == b"type" {
                                let value = String::from_utf8_lossy(&attr.value);
                                if value.split_ascii_whitespace().any(|v| v == wanted_type) {
                                    is_wanted = true;
                                }
                            }
                        }
                        if is_wanted {
                            in_wanted_nav = true;
                            nav_depth = 1;
                        } else if in_wanted_nav {
                            nav_depth += 1;
                        }
                    }
                    b"li" if in_wanted_nav => {
                        stack.push(ListItem {
                            href: None,
                            label: String::new(),
                            children: Vec::new(),
                        });
                    }
                    b"a" if in_wanted_nav && !stack.is_empty() => {
                        in_anchor_at_depth = Some(stack.len() - 1);
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == b"href"
                                && let Some(top) = stack.last_mut()
                            {
                                top.href = Some(
                                    String::from_utf8(attr.value.to_vec())
                                        .map_err(io::Error::other)?,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(depth) = in_anchor_at_depth
                    && let Some(item) = stack.get_mut(depth)
                {
                    let raw = String::from_utf8_lossy(e.as_ref());
                    item.label.push_str(&raw);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(depth) = in_anchor_at_depth
                    && let Some(item) = stack.get_mut(depth)
                {
                    let entity = String::from_utf8_lossy(e.as_ref());
                    if let Some(resolved) = resolve_entity(&entity) {
                        item.label.push_str(&resolved);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                match local {
                    b"a" if in_anchor_at_depth.is_some() => {
                        in_anchor_at_depth = None;
                    }
                    b"li" if in_wanted_nav => {
                        if let Some(item) = stack.pop()
                            && let Some(href) = item.href
                        {
                            play_order += 1;
                            let mut entry =
                                TocEntry::new(crate::util::trim_markup_space(&item.label), href);
                            entry.children = item.children;
                            entry.play_order = Some(play_order);
                            // Attach to the parent `<li>`, or to `root_children` at top level.
                            if let Some(parent) = stack.last_mut() {
                                parent.children.push(entry);
                            } else {
                                root_children.push(entry);
                            }
                        }
                    }
                    b"nav" if in_wanted_nav => {
                        nav_depth = nav_depth.saturating_sub(1);
                        if nav_depth == 0 {
                            in_wanted_nav = false;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Ok(root_children)
}

/// Parse EPUB 3 nav document landmarks.
pub fn parse_nav_landmarks(content: &str) -> io::Result<Vec<Landmark>> {
    // Labels are trimmed whole, keeping the spaces beside an entity reference.
    let mut reader = Reader::from_str(content);
    // `check_end_names` off: label text containing `<` parses.
    reader.config_mut().check_end_names = false;

    let mut landmarks = Vec::new();
    let mut in_landmarks_nav = false;
    let mut current_href: Option<String> = None;
    let mut current_epub_type: Option<String> = None;
    let mut current_label = String::new();
    let mut in_anchor = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());

                match local {
                    b"nav" => {
                        // Check for epub:type="landmarks"
                        for attr in e.attributes().flatten() {
                            let key = attr.key.as_ref();
                            let key_local = local_name(key);
                            if key_local == b"type" {
                                let value = String::from_utf8_lossy(&attr.value);
                                if value.split_ascii_whitespace().any(|v| v == "landmarks") {
                                    in_landmarks_nav = true;
                                }
                            }
                        }
                    }
                    b"a" if in_landmarks_nav => {
                        in_anchor = true;
                        current_label.clear();

                        for attr in e.attributes().flatten() {
                            let key = attr.key.as_ref();
                            let key_local = local_name(key);

                            match key_local {
                                b"href" => {
                                    current_href = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                b"type" => {
                                    current_epub_type = Some(
                                        String::from_utf8(attr.value.to_vec())
                                            .map_err(io::Error::other)?,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_anchor => {
                current_label.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::GeneralRef(e)) if in_anchor => {
                let entity = String::from_utf8_lossy(e.as_ref());
                if let Some(resolved) = resolve_entity(&entity) {
                    current_label.push_str(&resolved);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());

                match local {
                    b"nav" => {
                        in_landmarks_nav = false;
                    }
                    b"a" if in_anchor => {
                        in_anchor = false;

                        // A landmark needs both `href` and `epub:type`.
                        if let (Some(href), Some(epub_type)) =
                            (current_href.take(), current_epub_type.take())
                            && let Some(landmark_type) = epub_type_to_landmark(&epub_type)
                        {
                            landmarks.push(Landmark {
                                landmark_type,
                                href,
                                label: crate::util::trim_markup_space(&current_label).to_string(),
                                target: None,
                            });
                        }
                        current_label.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Ok(landmarks)
}

/// Parse EPUB 2.0 `<guide>` references in an OPF document.
pub fn parse_opf_guide(content: &str) -> io::Result<Vec<Landmark>> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().trim_text(true);
    let mut landmarks: Vec<Landmark> = Vec::new();
    let mut in_guide = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                if local == b"guide" {
                    in_guide = true;
                } else if in_guide
                    && local == b"reference"
                    && let Some(lm) = reference_attrs_to_landmark(&e)
                {
                    landmarks.push(lm);
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                if in_guide
                    && local == b"reference"
                    && let Some(lm) = reference_attrs_to_landmark(&e)
                {
                    landmarks.push(lm);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                let local = local_name(name.as_ref());
                if local == b"guide" {
                    in_guide = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(io::Error::other(e)),
            _ => {}
        }
    }

    Ok(landmarks)
}

fn reference_attrs_to_landmark(e: &quick_xml::events::BytesStart) -> Option<Landmark> {
    let mut ref_type: Option<String> = None;
    let mut href: Option<String> = None;
    let mut title = String::new();
    for attr in e.attributes().flatten() {
        match local_name(attr.key.as_ref()) {
            b"type" => {
                ref_type = String::from_utf8(attr.value.to_vec()).ok();
            }
            b"href" => {
                href = String::from_utf8(attr.value.to_vec()).ok();
            }
            b"title" => {
                if let Ok(v) = String::from_utf8(attr.value.to_vec()) {
                    title = v;
                }
            }
            _ => {}
        }
    }
    let (ref_type, href) = (ref_type?, href?);
    let landmark_type = guide_type_to_landmark(&ref_type)?;
    Some(Landmark {
        landmark_type,
        href,
        label: title,
        target: None,
    })
}

/// Map an EPUB 2 `<reference type="...">` value to a LandmarkType.
/// Sibling of `epub_type_to_landmark` for the EPUB-3 nav doc path.
fn guide_type_to_landmark(guide_type: &str) -> Option<LandmarkType> {
    match guide_type {
        "cover" => Some(LandmarkType::Cover),
        "title-page" | "titlepage" => Some(LandmarkType::TitlePage),
        "toc" => Some(LandmarkType::Toc),
        // EPUB 2 "text" is the start of body text.
        "text" => Some(LandmarkType::StartReading),
        "bodymatter" => Some(LandmarkType::BodyMatter),
        "preface" => Some(LandmarkType::Preface),
        "acknowledgements" | "acknowledgments" => Some(LandmarkType::Acknowledgements),
        "bibliography" => Some(LandmarkType::Bibliography),
        "glossary" => Some(LandmarkType::Glossary),
        "index" => Some(LandmarkType::Index),
        "loi" => Some(LandmarkType::Loi),
        "lot" => Some(LandmarkType::Lot),
        "notes" => Some(LandmarkType::Endnotes),
        _ => None,
    }
}

/// Map EPUB epub:type value to LandmarkType.
pub(crate) fn epub_type_to_landmark(epub_type: &str) -> Option<LandmarkType> {
    // epub:type can have multiple space-separated values; check each
    for value in epub_type.split_ascii_whitespace() {
        match value {
            "cover" => return Some(LandmarkType::Cover),
            "bodymatter" => return Some(LandmarkType::BodyMatter),
            "frontmatter" => return Some(LandmarkType::FrontMatter),
            "backmatter" => return Some(LandmarkType::BackMatter),
            "toc" => return Some(LandmarkType::Toc),
            "titlepage" | "title-page" => return Some(LandmarkType::TitlePage),
            "acknowledgments" | "acknowledgements" => return Some(LandmarkType::Acknowledgements),
            "bibliography" => return Some(LandmarkType::Bibliography),
            "glossary" => return Some(LandmarkType::Glossary),
            "index" => return Some(LandmarkType::Index),
            "preface" => return Some(LandmarkType::Preface),
            "endnotes" | "footnotes" | "notes" | "rearnotes" => {
                return Some(LandmarkType::Endnotes);
            }
            "loi" => return Some(LandmarkType::Loi),
            "lot" => return Some(LandmarkType::Lot),
            _ => {}
        }
    }
    None
}

struct ManifestItem {
    href: String,
    media_type: String,
    properties: Option<String>,
}

/// Strip UTF-8 BOM if present.
pub fn strip_bom(data: &[u8]) -> &[u8] {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        &data[3..]
    } else {
        data
    }
}

/// Extract local name from namespaced XML name (e.g., "dc:title" -> "title").
fn local_name(name: &[u8]) -> &[u8] {
    name.iter()
        .rposition(|&b| b == b':')
        .map(|i| &name[i + 1..])
        .unwrap_or(name)
}

/// Resolve XML entity references.
pub(crate) fn resolve_entity(entity: &str) -> Option<String> {
    match entity {
        "apos" => return Some("'".to_string()),
        "quot" => return Some("\"".to_string()),
        "lt" => return Some("<".to_string()),
        "gt" => return Some(">".to_string()),
        "amp" => return Some("&".to_string()),
        _ => {}
    }

    if let Some(hex) = entity.strip_prefix("#x") {
        if let Ok(code) = u32::from_str_radix(hex, 16)
            && let Some(c) = char::from_u32(code)
        {
            return Some(c.to_string());
        }
    } else if let Some(dec) = entity.strip_prefix('#')
        && let Ok(code) = dec.parse::<u32>()
        && let Some(c) = char::from_u32(code)
    {
        return Some(c.to_string());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_bom() {
        // With BOM
        let with_bom = &[0xEF, 0xBB, 0xBF, b'h', b'i'];
        assert_eq!(strip_bom(with_bom), b"hi");

        // Without BOM
        let without_bom = b"hello";
        assert_eq!(strip_bom(without_bom), b"hello");

        // Empty
        let empty: &[u8] = &[];
        assert_eq!(strip_bom(empty), empty);

        // Partial BOM (not stripped)
        let partial = &[0xEF, 0xBB, b'x'];
        assert_eq!(strip_bom(partial), partial);
    }

    #[test]
    fn test_local_name() {
        assert_eq!(local_name(b"title"), b"title");
        assert_eq!(local_name(b"dc:title"), b"title");
        assert_eq!(local_name(b"opf:meta"), b"meta");
        assert_eq!(local_name(b""), b"");
    }

    #[test]
    fn test_resolve_entity() {
        // Named entities
        assert_eq!(resolve_entity("apos"), Some("'".to_string()));
        assert_eq!(resolve_entity("quot"), Some("\"".to_string()));
        assert_eq!(resolve_entity("lt"), Some("<".to_string()));
        assert_eq!(resolve_entity("gt"), Some(">".to_string()));
        assert_eq!(resolve_entity("amp"), Some("&".to_string()));

        // Decimal numeric
        assert_eq!(resolve_entity("#65"), Some("A".to_string()));
        assert_eq!(resolve_entity("#8217"), Some("\u{2019}".to_string())); // right single quote

        // Hex numeric
        assert_eq!(resolve_entity("#x41"), Some("A".to_string()));
        assert_eq!(resolve_entity("#x2019"), Some("\u{2019}".to_string()));

        // Unknown
        assert_eq!(resolve_entity("nbsp"), None);
        assert_eq!(resolve_entity("invalid"), None);
    }

    #[test]
    fn test_parse_container_xml() {
        let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

        let result = parse_container_xml(container).unwrap();
        assert_eq!(result, "OEBPS/content.opf");
    }

    #[test]
    fn test_parse_container_xml_with_bom() {
        let mut container = vec![0xEF, 0xBB, 0xBF]; // BOM
        container.extend_from_slice(
            br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#,
        );

        let result = parse_container_xml(&container).unwrap();
        assert_eq!(result, "content.opf");
    }

    #[test]
    fn test_parse_opf_metadata() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:creator>Author One</dc:creator>
    <dc:creator>Author Two</dc:creator>
    <dc:language>en</dc:language>
    <dc:identifier>urn:isbn:1234567890</dc:identifier>
    <dc:publisher>Test Publisher</dc:publisher>
    <dc:description>A test book description.</dc:description>
    <dc:subject>Fiction</dc:subject>
    <dc:subject>Adventure</dc:subject>
    <dc:date>2024-01-15</dc:date>
    <dc:rights>Public Domain</dc:rights>
  </metadata>
  <manifest>
    <item id="chapter1" href="chapter1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
  </manifest>
  <spine toc="ncx">
    <itemref idref="chapter1"/>
  </spine>
</package>"#;

        let result = parse_opf(opf).unwrap();

        assert_eq!(result.metadata.title, "Test Book");
        assert_eq!(
            result.metadata.creator_names(),
            ["Author One", "Author Two"]
        );
        assert_eq!(result.metadata.language, "en");
        assert_eq!(result.metadata.identifier, "urn:isbn:1234567890");
        assert_eq!(
            result.metadata.publisher,
            Some("Test Publisher".to_string())
        );
        assert_eq!(
            result.metadata.description,
            Some("A test book description.".to_string())
        );
        assert_eq!(result.metadata.subjects, vec!["Fiction", "Adventure"]);
        assert_eq!(result.metadata.date, Some("2024-01-15".to_string()));
        assert_eq!(result.metadata.rights, Some("Public Domain".to_string()));

        assert_eq!(result.spine_ids, vec!["chapter1"]);
        assert_eq!(result.ncx_href, Some("toc.ncx".to_string()));
    }

    #[test]
    fn an_asin_that_is_the_only_identifier_is_the_identifier() {
        let opf = |ids: &str| {
            format!(
                r#"<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="ASIN">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
    <dc:title>t</dc:title>{ids}
  </metadata>
  <manifest><item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="c1"/></spine>
</package>"#
            )
        };

        let by_id = parse_opf(&opf(
            r#"<dc:identifier id="ASIN">B00EXAMPL3</dc:identifier>"#,
        ))
        .unwrap()
        .metadata;
        assert_eq!(by_id.identifier, "B00EXAMPL3");
        assert_eq!(by_id.asin.as_deref(), Some("B00EXAMPL3"));

        let by_scheme = parse_opf(&opf(
            r#"<dc:identifier opf:scheme="MOBI-ASIN">B000000001</dc:identifier>"#,
        ))
        .unwrap()
        .metadata;
        assert_eq!(by_scheme.identifier, "B000000001");
        assert_eq!(by_scheme.asin.as_deref(), Some("B000000001"));

        let with_other = parse_opf(&opf(
            r#"<dc:identifier id="ASIN">B00EXAMPL3</dc:identifier><dc:identifier>urn:uuid:5e2a</dc:identifier>"#,
        ))
        .unwrap()
        .metadata;
        assert_eq!(with_other.identifier, "urn:uuid:5e2a");
        assert_eq!(with_other.asin.as_deref(), Some("B00EXAMPL3"));

        let none = parse_opf(&opf("")).unwrap().metadata;
        assert_eq!(none.identifier, "");
        assert_eq!(none.asin, None);
    }

    #[test]
    fn test_parse_opf_cover_epub3() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title></metadata>
  <manifest>
    <item id="cover-img" href="images/cover.jpg" media-type="image/jpeg" properties="cover-image"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(
            result.metadata.cover_image,
            Some("images/cover.jpg".to_string())
        );
    }

    #[test]
    fn test_parse_opf_cover_epub2() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata>
    <dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title>
    <meta name="cover" content="cover-id"/>
  </metadata>
  <manifest>
    <item id="cover-id" href="cover.png" media-type="image/png"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.cover_image, Some("cover.png".to_string()));
    }

    #[test]
    fn test_parse_opf_elements_closed_by_end_tags() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata>
    <dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title>
    <meta name="cover" content="i7"></meta>
    <meta name="primary-writing-mode" content="vertical-rl"></meta>
  </metadata>
  <manifest>
    <item id="i7" href="front.png" media-type="image/png"></item>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"></item>
  </manifest>
  <spine><itemref idref="ch1" properties="page-spread-left"></itemref></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.manifest.len(), 2);
        assert_eq!(result.spine_ids, ["ch1"]);
        assert_eq!(result.spine_properties["ch1"], "page-spread-left");
        assert_eq!(result.metadata.cover_image.as_deref(), Some("front.png"));
        assert_eq!(
            result.metadata.primary_writing_mode.as_deref(),
            Some("vertical-rl")
        );
    }

    fn date_of(dates: &str) -> Option<String> {
        let opf = format!(
            r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" xmlns:opf="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Book</dc:title>
    {dates}
  </metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#
        );
        parse_opf(&opf).unwrap().metadata.date
    }

    #[test]
    fn a_modification_stamp_is_not_the_publication_date() {
        assert_eq!(
            date_of(
                r#"<dc:date>2020-02-01</dc:date>
                <dc:date opf:event="modification">2020-01-07</dc:date>"#
            )
            .as_deref(),
            Some("2020-02-01")
        );
        assert_eq!(
            date_of(
                r#"<dc:date opf:event="publication">1983-01-01</dc:date>
                <dc:date opf:event="modification">2018-07-02</dc:date>"#
            )
            .as_deref(),
            Some("1983-01-01")
        );
        assert_eq!(
            date_of(
                r#"<dc:date opf:event="epub-creation">2016</dc:date>
                <dc:date opf:event="original-publication">2015</dc:date>"#
            )
            .as_deref(),
            Some("2015")
        );
        assert_eq!(
            date_of(
                r#"<dc:date opf:event="creation">2011</dc:date>
                <dc:date opf:event="modification">2018-07-02</dc:date>"#
            )
            .as_deref(),
            Some("2011"),
            "a creation date stands in when nothing names the publication"
        );
        assert_eq!(
            date_of(r#"<dc:date opf:event="modification">2018-07-02</dc:date>"#),
            None,
            "a book stating only when it was modified states no publication date"
        );
    }

    #[test]
    fn the_spaces_beside_an_entity_reference_survive() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>
      Pride &amp; Prejudice
    </dc:title>
    <dc:creator>Smith &amp; Jones</dc:creator>
    <dc:publisher>Acme &amp; Sons</dc:publisher>
  </metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
        let m = parse_opf(opf).unwrap().metadata;
        assert_eq!(m.title, "Pride & Prejudice");
        assert_eq!(m.creator_names(), ["Smith & Jones"]);
        assert_eq!(m.publisher.as_deref(), Some("Acme & Sons"));

        let ncx = r#"<ncx><navMap><navPoint id="n1"><navLabel><text> Q &amp; A </text></navLabel><content src="a.xhtml"/></navPoint></navMap></ncx>"#;
        assert_eq!(parse_ncx(ncx).unwrap()[0].title, "Q & A");

        let nav = r#"<html xmlns:epub="http://www.idpf.org/2007/ops"><body><nav epub:type="toc"><ol>
          <li><a href="a.xhtml"><span>1</span> <span>Q &amp; A</span></a></li>
        </ol></nav><nav epub:type="landmarks"><ol>
          <li><a epub:type="bodymatter" href="a.xhtml">
            Start
          </a></li>
        </ol></nav></body></html>"#;
        assert_eq!(parse_nav_toc(nav).unwrap()[0].title, "1 Q & A");
        assert_eq!(parse_nav_landmarks(nav).unwrap()[0].label, "Start");
    }

    #[test]
    fn a_publication_event_outranks_an_unlabelled_date() {
        assert_eq!(
            date_of(
                r#"<dc:date>2011-08-31</dc:date>
                <dc:date opf:event="publication">2011-09-08</dc:date>"#
            )
            .as_deref(),
            Some("2011-09-08")
        );
    }

    #[test]
    fn test_parse_opf_primary_writing_mode() {
        // `primary-writing-mode` sets `metadata.primary_writing_mode`.
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata>
    <dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title>
    <meta name="primary-writing-mode" content="vertical-rl"/>
  </metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(
            result.metadata.primary_writing_mode,
            Some("vertical-rl".to_string())
        );
    }

    #[test]
    fn test_parse_opf_fixed_layout_manga() {
        // The `rendition:` and `fixed-layout-jp:` metas fill the fixed-layout fields.
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" prefix="rendition: http://www.idpf.org/vocab/rendition/#">
  <metadata>
    <dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Manga</dc:title>
    <meta property="rendition:layout">pre-paginated</meta>
    <meta property="rendition:spread">landscape</meta>
    <meta property="fixed-layout-jp:viewport">width=1444, height=2048</meta>
    <meta name="book-type" content="comic"/>
  </metadata>
  <manifest>
    <item id="p1" href="p1.xhtml" media-type="application/xhtml+xml"/>
    <item id="p2" href="p2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="p1" properties="page-spread-right"/>
    <itemref idref="p2" properties="page-spread-left"/>
  </spine>
</package>"#;

        let r = parse_opf(opf).unwrap();
        assert!(r.metadata.fixed_layout);
        assert_eq!(r.metadata.rendition_spread.as_deref(), Some("landscape"));
        assert_eq!(r.metadata.default_viewport, Some((1444, 2048)));
        assert_eq!(r.metadata.book_type.as_deref(), Some("comic"));
        assert_eq!(
            r.spine_properties.get("p1").map(String::as_str),
            Some("page-spread-right")
        );
        assert_eq!(
            crate::model::PageSpread::from_opf_properties(r.spine_properties.get("p2").unwrap()),
            Some(crate::model::PageSpread::Left)
        );
    }

    #[test]
    fn test_parse_viewport_forms() {
        assert_eq!(
            parse_viewport("width=1444, height=2048"),
            Some((1444, 2048))
        );
        assert_eq!(parse_viewport("1444x2048"), Some((1444, 2048)));
        assert_eq!(parse_viewport("garbage"), None);
    }

    #[test]
    fn test_parse_opf_no_primary_writing_mode_is_none() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title></metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.primary_writing_mode, None);
    }

    #[test]
    fn test_parse_opf_cover_fallback_by_manifest_id() {
        // With no `cover-image` and no `<meta name="cover">`, the image item
        // `cover` is the pick over the page `coverpage`.
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title></metadata>
  <manifest>
    <item id="coverpage" href="Text/coverpage.xhtml" media-type="application/xhtml+xml"/>
    <item id="cover" href="Images/cover.jpg" media-type="image/jpeg"/>
    <item id="ch1" href="Text/ch1.html" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="coverpage"/><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(
            result.metadata.cover_image,
            Some("Images/cover.jpg".to_string()),
            "should fall back to the image manifest item id=cover, not the cover page"
        );
    }

    #[test]
    fn test_parse_ncx_flat() {
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>Chapter 1</text></navLabel>
      <content src="ch1.xhtml"/>
    </navPoint>
    <navPoint id="np2" playOrder="2">
      <navLabel><text>Chapter 2</text></navLabel>
      <content src="ch2.xhtml"/>
    </navPoint>
  </navMap>
</ncx>"#;

        let result = parse_ncx(ncx).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].title, "Chapter 1");
        assert_eq!(result[0].href, "ch1.xhtml");
        assert_eq!(result[0].play_order, Some(1));
        assert_eq!(result[1].title, "Chapter 2");
        assert_eq!(result[1].href, "ch2.xhtml");
        assert_eq!(result[1].play_order, Some(2));
    }

    #[test]
    fn test_parse_ncx_tolerates_unescaped_angle_brackets() {
        // An unescaped `<` in the docTitle (`業物語 <物語>`) leaves the navMap
        // entries readable.
        let ncx = r#"<?xml version='1.0' encoding='utf-8'?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <docTitle><text>業物語 <物語> (講談社ＢＯＸ)</text></docTitle>
  <navMap>
    <navPoint id="np1" playOrder="1">
      <navLabel><text>あとがき</text></navLabel>
      <content src="Text/part0067.xhtml#link_005"/>
    </navPoint>
    <navPoint id="np2" playOrder="2">
      <navLabel><text>奥付</text></navLabel>
      <content src="Text/part0074.xhtml"/>
    </navPoint>
  </navMap>
</ncx>"#;

        let result = parse_ncx(ncx).unwrap();
        assert_eq!(
            result.len(),
            2,
            "navMap must survive the malformed docTitle"
        );
        assert_eq!(result[0].title, "あとがき");
        assert_eq!(result[0].href, "Text/part0067.xhtml#link_005");
        assert_eq!(result[1].title, "奥付");
    }

    #[test]
    fn test_parse_ncx_nested() {
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="part1" playOrder="1">
      <navLabel><text>Part I</text></navLabel>
      <content src="part1.xhtml"/>
      <navPoint id="ch1" playOrder="2">
        <navLabel><text>Chapter 1</text></navLabel>
        <content src="ch1.xhtml"/>
      </navPoint>
      <navPoint id="ch2" playOrder="3">
        <navLabel><text>Chapter 2</text></navLabel>
        <content src="ch2.xhtml"/>
      </navPoint>
    </navPoint>
  </navMap>
</ncx>"#;

        let result = parse_ncx(ncx).unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].title, "Part I");
        assert_eq!(result[0].children.len(), 2);
        assert_eq!(result[0].children[0].title, "Chapter 1");
        assert_eq!(result[0].children[1].title, "Chapter 2");
    }

    #[test]
    fn test_parse_nav_page_list_basic() {
        // `parse_nav_page_list` takes the page-list nav's entries alone: flat, in
        // order, `#page_N` fragments kept.
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc"><ol><li><a href="c1.xhtml">Chapter 1</a></li></ol></nav>
    <nav epub:type="page-list" hidden="">
      <ol>
        <li><a href="c9.xhtml">1</a></li>
        <li><a href="cZ.xhtml">3</a></li>
        <li><a href="cZ.xhtml#page_4">4</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let pages = parse_nav_page_list(nav).unwrap();
        assert_eq!(pages.len(), 3, "flat page list, toc excluded");
        assert!(
            pages.iter().all(|p| p.children.is_empty()),
            "page list never nests"
        );
        assert_eq!(pages[0].title, "1");
        assert_eq!(pages[0].href, "c9.xhtml");
        assert_eq!(pages[2].title, "4");
        assert_eq!(pages[2].href, "cZ.xhtml#page_4", "fragment preserved");

        // `parse_nav_toc` takes the toc nav's entries alone.
        let toc = parse_nav_toc(nav).unwrap();
        assert_eq!(toc.len(), 1);
        assert_eq!(toc[0].title, "Chapter 1");
    }

    #[test]
    fn test_parse_nav_page_list_absent() {
        // `parse_nav_page_list` of a doc with no page-list nav is empty.
        let nav = r#"<?xml version="1.0"?>
<html xmlns:epub="http://www.idpf.org/2007/ops"><body>
  <nav epub:type="toc"><ol><li><a href="c1.xhtml">Ch 1</a></li></ol></nav>
</body></html>"#;
        assert!(parse_nav_page_list(nav).unwrap().is_empty());
    }

    #[test]
    fn test_parse_ncx_page_list_basic() {
        // `parse_ncx_page_list` takes the pageTargets, `parse_ncx` the navMap.
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/">
  <navMap>
    <navPoint id="n1" playOrder="1">
      <navLabel><text>Chapter 1</text></navLabel>
      <content src="c1.xhtml"/>
    </navPoint>
  </navMap>
  <pageList>
    <navLabel><text>List of Pages</text></navLabel>
    <pageTarget id="p1" type="front" value="1" playOrder="23">
      <navLabel><text>i</text></navLabel>
      <content src="title.xhtml#page_i"/>
    </pageTarget>
    <pageTarget id="p2" type="normal" value="2" playOrder="2">
      <navLabel><text>2</text></navLabel>
      <content src="c1.xhtml#page_2"/>
    </pageTarget>
  </pageList>
</ncx>"#;

        let pages = parse_ncx_page_list(ncx).unwrap();
        assert_eq!(pages.len(), 2, "the list's own navLabel is not an entry");
        assert!(
            pages.iter().all(|p| p.children.is_empty()),
            "page list never nests"
        );
        assert_eq!(pages[0].title, "i");
        assert_eq!(pages[0].href, "title.xhtml#page_i");
        assert_eq!(pages[1].title, "2");
        assert_eq!(pages[1].href, "c1.xhtml#page_2");
        // `play_order` counts document order, not the `playOrder` attribute.
        assert_eq!(pages[0].play_order, Some(1));
        assert_eq!(pages[1].play_order, Some(2));

        let toc = parse_ncx(ncx).unwrap();
        assert_eq!(toc.len(), 1);
        assert_eq!(toc[0].title, "Chapter 1");
    }

    #[test]
    fn test_parse_ncx_page_list_fragmentless_src() {
        // A `content/@src` with no fragment keeps its href.
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/">
  <pageList>
    <pageTarget id="p1" type="normal" value="1">
      <navLabel><text>1</text></navLabel>
      <content src="c9.xhtml"/>
    </pageTarget>
    <pageTarget id="p2" type="normal" value="2">
      <navLabel><text>2</text></navLabel>
      <content src="c9.xhtml"/>
    </pageTarget>
  </pageList>
</ncx>"#;

        let pages = parse_ncx_page_list(ncx).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].href, "c9.xhtml");
        assert_eq!(pages[1].href, "c9.xhtml");
    }

    #[test]
    fn test_parse_ncx_page_list_absent() {
        // A navMap alone yields no entries.
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/">
  <navMap>
    <navPoint id="n1" playOrder="1">
      <navLabel><text>Chapter 1</text></navLabel>
      <content src="c1.xhtml"/>
    </navPoint>
  </navMap>
</ncx>"#;
        assert!(parse_ncx_page_list(ncx).unwrap().is_empty());
    }

    #[test]
    fn test_parse_ncx_content_closed_by_end_tag() {
        let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/">
  <navMap>
    <navPoint id="n1" playOrder="1">
      <navLabel><text>Chapter 1</text></navLabel>
      <content src="c1.xhtml"></content>
    </navPoint>
  </navMap>
  <pageList>
    <pageTarget id="p1" type="normal" value="1">
      <navLabel><text>1</text></navLabel>
      <content src="c1.xhtml#page_1"></content>
    </pageTarget>
  </pageList>
</ncx>"#;

        let toc = parse_ncx(ncx).unwrap();
        assert_eq!(toc.len(), 1);
        assert_eq!(toc[0].href, "c1.xhtml");
        let pages = parse_ncx_page_list(ncx).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].href, "c1.xhtml#page_1");
    }

    #[test]
    fn test_parse_nav_landmarks_basic() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav id="landmarks" epub:type="landmarks">
      <ol>
        <li><a href="text/cover.xhtml" epub:type="cover">Cover</a></li>
        <li><a href="text/chapter1.xhtml" epub:type="bodymatter">Start Reading</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].landmark_type, LandmarkType::Cover);
        assert_eq!(result[0].href, "text/cover.xhtml");
        assert_eq!(result[0].label, "Cover");
        assert_eq!(result[1].landmark_type, LandmarkType::BodyMatter);
        assert_eq!(result[1].href, "text/chapter1.xhtml");
        assert_eq!(result[1].label, "Start Reading");
    }

    #[test]
    fn test_parse_nav_landmarks_all_types() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="landmarks">
      <ol>
        <li><a href="cover.xhtml" epub:type="cover">Cover</a></li>
        <li><a href="title.xhtml" epub:type="titlepage">Title Page</a></li>
        <li><a href="toc.xhtml" epub:type="toc">Table of Contents</a></li>
        <li><a href="front.xhtml" epub:type="frontmatter">Front Matter</a></li>
        <li><a href="body.xhtml" epub:type="bodymatter">Body</a></li>
        <li><a href="back.xhtml" epub:type="backmatter">Back Matter</a></li>
        <li><a href="ack.xhtml" epub:type="acknowledgments">Acknowledgments</a></li>
        <li><a href="bib.xhtml" epub:type="bibliography">Bibliography</a></li>
        <li><a href="gloss.xhtml" epub:type="glossary">Glossary</a></li>
        <li><a href="index.xhtml" epub:type="index">Index</a></li>
        <li><a href="preface.xhtml" epub:type="preface">Preface</a></li>
        <li><a href="notes.xhtml" epub:type="endnotes">Endnotes</a></li>
        <li><a href="loi.xhtml" epub:type="loi">List of Illustrations</a></li>
        <li><a href="lot.xhtml" epub:type="lot">List of Tables</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        assert_eq!(result.len(), 14);
        assert_eq!(result[0].landmark_type, LandmarkType::Cover);
        assert_eq!(result[1].landmark_type, LandmarkType::TitlePage);
        assert_eq!(result[2].landmark_type, LandmarkType::Toc);
        assert_eq!(result[3].landmark_type, LandmarkType::FrontMatter);
        assert_eq!(result[4].landmark_type, LandmarkType::BodyMatter);
        assert_eq!(result[5].landmark_type, LandmarkType::BackMatter);
        assert_eq!(result[6].landmark_type, LandmarkType::Acknowledgements);
        assert_eq!(result[7].landmark_type, LandmarkType::Bibliography);
        assert_eq!(result[8].landmark_type, LandmarkType::Glossary);
        assert_eq!(result[9].landmark_type, LandmarkType::Index);
        assert_eq!(result[10].landmark_type, LandmarkType::Preface);
        assert_eq!(result[11].landmark_type, LandmarkType::Endnotes);
        assert_eq!(result[12].landmark_type, LandmarkType::Loi);
        assert_eq!(result[13].landmark_type, LandmarkType::Lot);
    }

    #[test]
    fn test_parse_nav_landmarks_ignores_toc_nav() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc">
      <ol>
        <li><a href="ch1.xhtml">Chapter 1</a></li>
      </ol>
    </nav>
    <nav epub:type="landmarks">
      <ol>
        <li><a href="cover.xhtml" epub:type="cover">Cover</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        // `result` holds the landmark alone, no TOC entry.
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].landmark_type, LandmarkType::Cover);
    }

    #[test]
    fn test_parse_nav_landmarks_footnotes_variants() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="landmarks">
      <ol>
        <li><a href="fn.xhtml" epub:type="footnotes">Footnotes</a></li>
        <li><a href="notes.xhtml" epub:type="notes">Notes</a></li>
        <li><a href="rn.xhtml" epub:type="rearnotes">Rear Notes</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        // `footnotes`, `notes` and `rearnotes` each map to `LandmarkType::Endnotes`.
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].landmark_type, LandmarkType::Endnotes);
        assert_eq!(result[1].landmark_type, LandmarkType::Endnotes);
        assert_eq!(result[2].landmark_type, LandmarkType::Endnotes);
    }

    #[test]
    fn test_parse_nav_landmarks_unknown_type_skipped() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="landmarks">
      <ol>
        <li><a href="cover.xhtml" epub:type="cover">Cover</a></li>
        <li><a href="unknown.xhtml" epub:type="custom-type">Custom</a></li>
        <li><a href="body.xhtml" epub:type="bodymatter">Body</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        // `result` skips `custom-type`.
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].landmark_type, LandmarkType::Cover);
        assert_eq!(result[1].landmark_type, LandmarkType::BodyMatter);
    }

    #[test]
    fn test_parse_nav_landmarks_empty() {
        let nav = r#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
  <body>
    <nav epub:type="toc">
      <ol>
        <li><a href="ch1.xhtml">Chapter 1</a></li>
      </ol>
    </nav>
  </body>
</html>"#;

        let result = parse_nav_landmarks(nav).unwrap();

        // `result` of a doc with no landmarks nav is empty.
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_opf_nav_href() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title></metadata>
  <manifest>
    <item id="nav" href="toc.xhtml" media-type="application/xhtml+xml" properties="nav"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.nav_href, Some("toc.xhtml".to_string()));
    }

    #[test]
    fn test_parse_opf_no_nav() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">Book</dc:title></metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
  </manifest>
  <spine toc="ncx"><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.nav_href, None);
    }

    #[test]
    fn test_parse_opf_dcterms_modified() {
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:language>en</dc:language>
    <meta property="dcterms:modified">2024-01-15T12:00:00Z</meta>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

        let result = parse_opf(opf).unwrap();
        assert_eq!(
            result.metadata.modified_date,
            Some("2024-01-15T12:00:00Z".to_string())
        );
    }

    #[test]
    fn test_parse_opf_contributor_with_role() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:language>en</dc:language>
    <dc:contributor id="contrib1">John Translator</dc:contributor>
    <meta refines="#contrib1" property="role" scheme="marc:relators">trl</meta>
    <meta refines="#contrib1" property="file-as">Translator, John</meta>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.contributors.len(), 1);
        assert_eq!(result.metadata.contributors[0].name, "John Translator");
        assert_eq!(result.metadata.contributors[0].roles, ["trl"]);
        assert_eq!(
            result.metadata.contributors[0].file_as,
            Some("Translator, John".to_string())
        );
    }

    #[test]
    fn test_parse_opf_collection_series() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>The Second Book</dc:title>
    <dc:language>en</dc:language>
    <meta property="belongs-to-collection" id="series1">My Awesome Series</meta>
    <meta refines="#series1" property="collection-type">series</meta>
    <meta refines="#series1" property="group-position">2</meta>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert!(result.metadata.collection.is_some());
        let coll = result.metadata.collection.unwrap();
        assert_eq!(coll.name, "My Awesome Series");
        assert_eq!(coll.collection_type, Some("series".to_string()));
        assert_eq!(coll.position, Some(2.0));
    }

    #[test]
    fn test_parse_opf_title_file_as() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title id="title1">The Great Adventure</dc:title>
    <meta refines="#title1" property="file-as">Great Adventure, The</meta>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.title, "The Great Adventure");
        assert_eq!(
            result.metadata.title_sort,
            Some("Great Adventure, The".to_string())
        );
    }

    #[test]
    fn test_parse_opf_author_file_as() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:creator id="author1">Jane Doe</dc:creator>
    <meta refines="#author1" property="file-as">Doe, Jane</meta>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.creator_names(), ["Jane Doe"]);
        assert_eq!(result.metadata.creator_sort_keys(), ["Doe, Jane"]);
    }

    #[test]
    fn test_parse_opf_author_file_as_per_creator() {
        // Each creator's `file-as` refinement keys that creator alone.
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:creator id="a1">サン・テグジュペリ</dc:creator>
    <meta refines="#a1" property="file-as">サン テグジュペリ</meta>
    <dc:creator id="a2">管 啓次郎</dc:creator>
    <meta refines="#a2" property="file-as">スガ ケイジロウ</meta>
    <dc:language>ja</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(
            result.metadata.creator_names(),
            ["サン・テグジュペリ", "管 啓次郎"]
        );
        assert_eq!(
            result.metadata.creator_sort_keys(),
            ["サン テグジュペリ", "スガ ケイジロウ"]
        );
    }

    #[test]
    fn creator_roles_come_from_refinements_and_epub2_attributes() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" xmlns:opf="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>T</dc:title>
    <dc:creator id="creator01">山田 太郎</dc:creator>
    <dc:creator id="creator02">絵師 花子</dc:creator>
    <dc:creator opf:role="aut" id="c3">Ann Two</dc:creator>
    <dc:creator id="c4">Ann Writer</dc:creator>
    <dc:creator>Unroled</dc:creator>
    <dc:contributor opf:role="bkp" opf:file-as="calibre">calibre (7.23.0)</dc:contributor>
    <meta refines="#creator01" property="role" scheme="marc:relators">aut</meta>
    <meta refines="#creator02" property="role" scheme="marc:relators"> ill </meta>
    <meta refines="#c3" property="role" scheme="marc:relators">aut</meta>
    <meta refines="#c4" property="role" scheme="marc:relators">aut</meta>
    <meta refines="#c4" property="role" scheme="marc:relators">dto</meta>
    <meta refines="#missing" property="role" scheme="marc:relators">ill</meta>
    <dc:language>ja</dc:language>
  </metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;
        let m = parse_opf(opf).unwrap().metadata;
        let roles: Vec<(&str, Vec<&str>)> = m
            .creators
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.roles.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            roles,
            [
                ("山田 太郎", vec!["aut"]),
                ("絵師 花子", vec!["ill"]),
                ("Ann Two", vec!["aut"]),
                ("Ann Writer", vec!["aut", "dto"]),
                ("Unroled", vec![]),
            ],
            "a refinement naming no element is dropped; the attribute and a refinement stating the same role count once"
        );
        assert_eq!(m.contributors[0].roles, ["bkp"]);
        assert_eq!(m.contributors[0].file_as.as_deref(), Some("calibre"));
    }

    #[test]
    fn test_parse_opf_author_file_as_first_only() {
        // `opf:file-as` on the first creator only keys that creator.
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" xmlns:opf="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:creator opf:file-as="Doe, Jane">Jane Doe</dc:creator>
    <dc:creator>John Smith</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.creator_names(), ["Jane Doe", "John Smith"]);
        assert_eq!(result.metadata.creator_sort_keys(), ["Doe, Jane"]);
    }

    #[test]
    fn test_parse_opf_collection_fractional_position() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Book 3.5</dc:title>
    <dc:language>en</dc:language>
    <meta property="belongs-to-collection" id="s1">Series Name</meta>
    <meta refines="#s1" property="group-position">3.5</meta>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert!(result.metadata.collection.is_some());
        let coll = result.metadata.collection.unwrap();
        assert_eq!(coll.position, Some(3.5));
    }

    #[test]
    fn test_parse_opf_multiple_contributors() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Test Book</dc:title>
    <dc:language>en</dc:language>
    <dc:contributor id="c1">Translator Name</dc:contributor>
    <meta refines="#c1" property="role">trl</meta>
    <dc:contributor id="c2">Editor Name</dc:contributor>
    <meta refines="#c2" property="role">edt</meta>
    <dc:contributor id="c3">Illustrator Name</dc:contributor>
    <meta refines="#c3" property="role">ill</meta>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        assert_eq!(result.metadata.contributors.len(), 3);

        // Find translator
        let translator = result
            .metadata
            .contributors
            .iter()
            .find(|c| c.has_role("trl"));
        assert!(translator.is_some());
        assert_eq!(translator.unwrap().name, "Translator Name");

        // Find editor
        let editor = result
            .metadata
            .contributors
            .iter()
            .find(|c| c.has_role("edt"));
        assert!(editor.is_some());
        assert_eq!(editor.unwrap().name, "Editor Name");
    }

    #[test]
    fn test_parse_opf_multiple_titles_uses_first() {
        let opf = r##"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title id="title1">The First Title</dc:title>
    <dc:title id="title2">The Second Title</dc:title>
    <dc:title id="title3">The Third Title</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"##;

        let result = parse_opf(opf).unwrap();
        // `metadata.title` takes the first `<dc:title>`.
        assert_eq!(result.metadata.title, "The First Title");
    }
}
