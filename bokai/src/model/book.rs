//! Core data types and runtime handle for ebooks: [`Book`] over a format's
//! [`crate::import::Importer`], with the [`Metadata`], [`TocEntry`],
//! [`Landmark`] and [`SpineEntry`] it reaches through one surface.

use std::collections::{HashMap, HashSet};
use std::io::{self, Seek, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::export::{Azw3Exporter, EpubExporter, Exporter, KfxExporter, MarkdownExporter};
use crate::import::{
    Azw3Importer, ChapterId, EpubImporter, Importer, KfxImporter, MobiImporter, SpineEntry,
};
use crate::io::MemorySource;
use crate::model::resolved::resolve_book_links;
use crate::model::{AnchorTarget, Chapter, Node, NodeId, ResolvedLinks, Role, TextRange};
use crate::style::{ComputedStyle, Display, Length, StyleId};

/// Ebook file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// EPUB format (EPUB 2 or 3)
    Epub,
    /// AZW3/KF8 format (modern Kindle, input-only)
    Azw3,
    /// MOBI format (legacy Kindle, input-only)
    Mobi,
    /// KFX format (Kindle Format 10)
    Kfx,
    /// Markdown (export only)
    Markdown,
}

/// A resource (image, font, CSS, etc.) with its data and media type.
#[derive(Debug, Clone)]
pub struct Resource {
    pub data: Vec<u8>,
    pub media_type: String,
}

/// A person or body credited for the book, with its sort key and roles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Contributor {
    pub name: String,
    /// Sort key: EPUB `file-as`, KFX `author_pronunciation`, EXTH 517.
    pub file_as: Option<String>,
    /// MARC relator codes (`aut`, `ill`, `edt`, `trl`, …) as stated; empty when none is.
    pub roles: Vec<String>,
}

impl Contributor {
    /// A credit with a name and nothing else stated.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// The same credit stating one role.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.roles.push(role.into());
        self
    }

    /// Whether `role` is among the stated roles, ASCII case aside.
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r.eq_ignore_ascii_case(role))
    }
}

/// Collection/series information.
#[derive(Debug, Clone)]
pub struct CollectionInfo {
    pub name: String,
    /// "series" or "set"
    pub collection_type: Option<String>,
    /// group-position (1, 2, 3.5, etc.)
    pub position: Option<f64>,
}

/// Whether two creators' role lists state the same roles: order, case and blanks
/// aside, a list stating none reading as `aut`, the role of a creator stating
/// none.
pub fn roles_agree(a: &[String], b: &[String]) -> bool {
    fn set(roles: &[String]) -> std::collections::BTreeSet<String> {
        let set: std::collections::BTreeSet<String> = roles
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .collect();
        if set.is_empty() {
            std::collections::BTreeSet::from(["aut".to_string()])
        } else {
            set
        }
    }
    set(a) == set(b)
}

/// `names` joined into one text field: by `、` when every name is CJK, else by ` & `.
pub fn join_names(names: &[String]) -> String {
    if names.len() > 1 && names.iter().all(|n| n.chars().any(crate::text::is_cjk)) {
        names.join("、")
    } else {
        names.join(" & ")
    }
}

/// Whether an author's sort key for `old` holds for `new`: the same words in any
/// order, case, commas and spacing aside (`Doe, Jane` → `Jane Doe`, `太宰治` →
/// `太宰 治`).
pub fn sort_key_survives(old: &str, new: &str) -> bool {
    let squeezed = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace() && *c != ',')
            .flat_map(char::to_lowercase)
            .collect()
    };
    let words = |s: &str| -> Vec<String> {
        let mut w: Vec<String> = s
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        w.sort_unstable();
        w
    };
    squeezed(old) == squeezed(new) || words(old) == words(new)
}

/// Which flavour of periodical a book is, by its `cde_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeriodicalKind {
    /// MOBI header type 259, `cdetype = MAGZ`.
    Magazine,
    /// MOBI header type 257, `cdetype = NWPR`.
    Newspaper,
    /// MOBI header type 258, `cdetype = FEED`.
    Blog,
}

impl PeriodicalKind {
    /// The four-letter content type KFX writes as `cde_content_type`.
    pub fn cde_type(self) -> &'static str {
        match self {
            PeriodicalKind::Magazine => "MAGZ",
            PeriodicalKind::Newspaper => "NWPR",
            PeriodicalKind::Blog => "FEED",
        }
    }

    /// From an EXTH 501 / KFX `cde_content_type` value.
    pub fn from_cde_type(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "MAGZ" => Some(PeriodicalKind::Magazine),
            "NWPR" => Some(PeriodicalKind::Newspaper),
            "FEED" => Some(PeriodicalKind::Blog),
            _ => None,
        }
    }

    /// From a MOBI header type: 257 `News`, 258 `News_Feed`, 259 `News_Magazine`;
    /// `None` for any other.
    pub fn from_mobi_type(t: u32) -> Option<Self> {
        match t {
            257 => Some(PeriodicalKind::Newspaper),
            258 => Some(PeriodicalKind::Blog),
            259 => Some(PeriodicalKind::Magazine),
            _ => None,
        }
    }
}

/// Book metadata (Dublin Core + extensions)
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub title: String,
    /// Primary credits in order: EPUB `<dc:creator>`, KFX `author`, EXTH 100, PDF `/Author`.
    pub creators: Vec<Contributor>,
    pub language: String,
    pub identifier: String,
    /// The ASIN, apart from `identifier`; EPUB `<dc:identifier opf:scheme="ASIN">`.
    pub asin: Option<String>,
    pub publisher: Option<String>,
    pub description: Option<String>,
    pub subjects: Vec<String>,
    pub date: Option<String>,
    pub rights: Option<String>,
    pub cover_image: Option<String>,
    /// dcterms:modified timestamp
    pub modified_date: Option<String>,
    /// The secondary credits: EPUB `<dc:contributor>`, bokai's KFX `translator`.
    pub contributors: Vec<Contributor>,
    /// file-as for title (sort key)
    pub title_sort: Option<String>,
    /// belongs-to-collection (series info)
    pub collection: Option<CollectionInfo>,
    /// OPF spine `page-progression-direction`: "ltr" | "rtl" | "default".
    pub page_progression_direction: Option<String>,
    /// OPF `<meta name="primary-writing-mode">`: "vertical-rl" (Japanese), "vertical-lr".
    pub primary_writing_mode: Option<String>,
    /// `rendition:layout = pre-paginated`, exported as FXL OPF metadata or a fixed-layout KFX.
    pub fixed_layout: bool,
    /// `book-type` OPF hint, `"comic"` or `"children"`, read with `fixed_layout`.
    pub book_type: Option<String>,
    /// `rendition:spread` of a fixed-layout book, e.g. `"landscape"` for two-page spreads.
    pub rendition_spread: Option<String>,
    /// The `OrientationLock` the source declared. Read with `fixed_layout`.
    pub orientation_lock: Option<OrientationLock>,
    /// Book-level FXL page viewport `(width, height)` in px (`original-resolution`).
    pub default_viewport: Option<(u32, u32)>,
    /// `PeriodicalKind` of a periodical issue, `None` for a book; its issue date is `date`.
    pub periodical: Option<PeriodicalKind>,
}

impl Metadata {
    /// Every creator's name, in order: the author list of a format that states no
    /// roles.
    pub fn creator_names(&self) -> Vec<String> {
        self.creators.iter().map(|c| c.name.clone()).collect()
    }

    /// `identifier`, else a v5 UUID URN over the title and creator names.
    pub fn identity(&self) -> String {
        if !self.identifier.is_empty() {
            return self.identifier.clone();
        }
        let mut name = self.title.clone();
        for creator in &self.creators {
            name.push('\n');
            name.push_str(&creator.name);
        }
        format!("urn:uuid:{}", crate::util::uuid_v5(&name))
    }

    /// One sort key per creator up to the last that states one, a creator stating
    /// none standing in with its name: the positional form of KFX
    /// `author_pronunciation` and EXTH 517.
    pub fn creator_sort_keys(&self) -> Vec<String> {
        let len = self
            .creators
            .iter()
            .rposition(|c| c.file_as.is_some())
            .map_or(0, |i| i + 1);
        self.creators[..len]
            .iter()
            .map(|c| c.file_as.clone().unwrap_or_else(|| c.name.clone()))
            .collect()
    }
}

/// A declared screen-orientation lock. `kindle_value` spells it for KF8
/// `orientation-lock` and KFX `book_orientation_lock`, `rendition_value` for
/// EPUB 3 `rendition:orientation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrientationLock {
    /// `none` in the Kindle vocabulary, `auto` in EPUB.
    Auto,
    Portrait,
    Landscape,
}

impl OrientationLock {
    /// `none` / `portrait` / `landscape`.
    pub fn kindle_value(self) -> &'static str {
        match self {
            OrientationLock::Auto => "none",
            OrientationLock::Portrait => "portrait",
            OrientationLock::Landscape => "landscape",
        }
    }

    /// `auto` / `portrait` / `landscape`.
    pub fn rendition_value(self) -> &'static str {
        match self {
            OrientationLock::Auto => "auto",
            OrientationLock::Portrait => "portrait",
            OrientationLock::Landscape => "landscape",
        }
    }

    /// Parse `none` / `auto` / `portrait` / `landscape`, case-insensitive.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "auto" => Some(OrientationLock::Auto),
            "portrait" => Some(OrientationLock::Portrait),
            "landscape" => Some(OrientationLock::Landscape),
            _ => None,
        }
    }
}

/// A rectangle on a fixed-layout page, as fractions of the page box: `0.0` is its
/// left/top edge and `1.0` its right/bottom. `left` and `top` go negative, and
/// `left + width` past `1.0`, for a magnified view's image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// One author-drawn comic panel on a fixed-layout page: a KF8
/// `app-amzn-magnify` region, a KFX `zoom_panel`. Tapping `source` magnifies
/// the page to fill `window` with `image`; `ordinal` orders the panels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Panel {
    /// Reading order within the page, as the source numbers it.
    pub ordinal: u32,
    /// The panel's own rectangle on the page.
    pub source: PanelRect,
    /// The rectangle the magnified view occupies, in page fractions.
    pub window: PanelRect,
    /// The page image at magnified scale, in fractions of `window`.
    pub image: PanelRect,
}

/// Which half of a two-page spread a fixed-layout page occupies — the OPF
/// spine itemref `page-spread-left` / `page-spread-right` /
/// `rendition:page-spread-center` property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSpread {
    Left,
    Right,
    Center,
}

impl PageSpread {
    /// The OPF spine itemref property token.
    pub fn opf_property(self) -> &'static str {
        match self {
            PageSpread::Left => "page-spread-left",
            PageSpread::Right => "page-spread-right",
            PageSpread::Center => "rendition:page-spread-center",
        }
    }

    /// Parse from an OPF itemref `properties` attribute value.
    pub fn from_opf_properties(props: &str) -> Option<Self> {
        props.split_whitespace().find_map(|p| match p {
            "page-spread-left" | "rendition:page-spread-left" => Some(PageSpread::Left),
            "page-spread-right" | "rendition:page-spread-right" => Some(PageSpread::Right),
            "page-spread-center" | "rendition:page-spread-center" => Some(PageSpread::Center),
            _ => None,
        })
    }
}

/// A table of contents entry (hierarchical)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    pub title: String,
    pub href: String,
    pub children: Vec<TocEntry>,
    /// Play order for sorting (from NCX playOrder attribute)
    pub play_order: Option<usize>,
    /// Resolved target (set by `resolve_links()`)
    pub target: Option<AnchorTarget>,
}

impl crate::model::toc_shape::TocNode for TocEntry {
    fn label(&self) -> &str {
        &self.title
    }
    fn set_label(&mut self, label: String) {
        self.title = label;
    }
    fn children(&self) -> &[Self] {
        &self.children
    }
    fn set_children(&mut self, children: Vec<Self>) {
        self.children = children;
    }
    /// The href, fragment included, that two entries landing on one place share.
    fn target_key(&self) -> String {
        self.href.clone()
    }
}

impl Ord for TocEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.play_order.cmp(&other.play_order)
    }
}

impl PartialOrd for TocEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Type of landmark in a book's navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LandmarkType {
    /// Cover page (image)
    Cover,
    /// Title page
    TitlePage,
    /// Table of contents
    Toc,
    /// Start reading location (where the book opens)
    StartReading,
    /// Beginning of body/main content
    BodyMatter,
    /// Front matter (preface, introduction, etc.)
    FrontMatter,
    /// Back matter (appendix, index, etc.)
    BackMatter,
    /// Acknowledgements
    Acknowledgements,
    /// Bibliography
    Bibliography,
    /// Glossary
    Glossary,
    /// Index
    Index,
    /// Preface
    Preface,
    /// Endnotes/Footnotes
    Endnotes,
    /// List of illustrations
    Loi,
    /// List of tables
    Lot,
}

impl LandmarkType {
    /// Human-readable name for a landmark whose source carried no label of its
    /// own: a cover marked with a placeholder, or a reading-start marker
    /// carrying nothing at all.
    pub fn default_label(self) -> &'static str {
        match self {
            Self::Cover => "Cover",
            Self::TitlePage => "Title Page",
            Self::Toc => "Table of Contents",
            Self::FrontMatter => "Front Matter",
            Self::BackMatter => "Back Matter",
            Self::Acknowledgements => "Acknowledgments",
            Self::Bibliography => "Bibliography",
            Self::Glossary => "Glossary",
            Self::Index => "Index",
            Self::Preface => "Preface",
            Self::Endnotes => "Notes",
            Self::Loi => "List of Illustrations",
            Self::Lot => "List of Tables",
            Self::StartReading | Self::BodyMatter => "Start of Content",
        }
    }

    /// Whether this landmark names a part of the book, belonging in a chapter
    /// list. `StartReading` and `BodyMatter` mark a place the chapter list
    /// carries under the chapter's own name.
    pub fn names_a_section(self) -> bool {
        !matches!(self, Self::StartReading | Self::BodyMatter)
    }
}

/// A landmark navigation entry: a structural location in a book — cover,
/// start of content, endnotes — that navigation and reader features target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landmark {
    /// Type of landmark
    pub landmark_type: LandmarkType,
    /// Target href (file path with optional fragment)
    pub href: String,
    /// Display label
    pub label: String,
    /// Resolved target (set by `resolve_links()`)
    pub target: Option<AnchorTarget>,
}

/// Runtime handle for an ebook: `Book` wraps a format-specific `Importer` and
/// reaches its metadata, table of contents and content through one surface.
pub struct Book {
    backend: Box<dyn Importer>,
    /// Parsed IR chapters, cached for normalized export.
    ir_cache: Arc<RwLock<HashMap<ChapterId, Arc<Chapter>>>>,
    /// Metadata shadowing the backend's; `None` keeps the backend's verbatim.
    meta_override: Option<Metadata>,
    /// How raster images encode into a KFX export; see [`Book::set_image_color_mode`].
    image_color_mode: crate::jxr::ColorMode,
    /// Worker-thread cap for parallel stages; `0` = the platform's parallelism.
    max_workers: usize,
    /// Pictures standing in for grapheme clusters ([`Book::set_glyph_pictures`]).
    glyph_pictures: Option<GlyphPictures>,
}

/// A picture of one grapheme cluster, set in a book's text in its place: an
/// inline image `width` by `height` ems with its bottom edge on the baseline
/// and the cluster as its alt text. See [`Book::set_glyph_pictures`].
#[derive(Debug, Clone)]
pub struct GlyphPicture {
    pub cluster: String,
    /// A PNG.
    pub png: Vec<u8>,
    /// The picture's width, in ems.
    pub width: f32,
    /// The picture's height, in ems.
    pub height: f32,
}

/// The pictures [`Book::set_glyph_pictures`] installed and the asset paths
/// they are served at.
struct GlyphPictures {
    pictures: Vec<GlyphPicture>,
    /// `paths[k]` serves `pictures[k]`.
    paths: Vec<PathBuf>,
    /// The index into `pictures` of each cluster's picture, the first given.
    by_cluster: HashMap<String, usize>,
    /// The backend's assets, then `paths`.
    assets: Vec<PathBuf>,
}

/// A piece of a text node's text: a byte range of it, or the index of the
/// picture standing in for a cluster.
enum Piece {
    Text(Range<usize>),
    Picture(usize),
}

impl GlyphPictures {
    /// `pictures`, each served at `glyphs/glyph-<code points>.png`, numbered
    /// where that path or its file name is among `existing`.
    fn new(pictures: Vec<GlyphPicture>, existing: &[PathBuf]) -> Self {
        let names: HashSet<&std::ffi::OsStr> =
            existing.iter().filter_map(|p| p.file_name()).collect();
        let mut paths: Vec<PathBuf> = Vec::with_capacity(pictures.len());
        let mut by_cluster = HashMap::with_capacity(pictures.len());
        for (k, picture) in pictures.iter().enumerate() {
            let points: Vec<String> = picture
                .cluster
                .chars()
                .map(|c| format!("{:x}", u32::from(c)))
                .collect();
            let stem = format!("glyph-{}", points.join("-"));
            let path = (1..)
                .map(|n| match n {
                    1 => PathBuf::from(format!("glyphs/{stem}.png")),
                    n => PathBuf::from(format!("glyphs/{stem}-{n}.png")),
                })
                .find(|p| {
                    !existing.contains(p)
                        && !p.file_name().is_some_and(|name| names.contains(name))
                        && !paths.contains(p)
                })
                .unwrap_or_default();
            paths.push(path);
            by_cluster.entry(picture.cluster.clone()).or_insert(k);
        }
        let assets = existing.iter().chain(&paths).cloned().collect();
        Self {
            pictures,
            paths,
            by_cluster,
            assets,
        }
    }

    /// The PNG served at `path`.
    fn png_at(&self, path: &Path) -> Option<&[u8]> {
        let k = self.paths.iter().position(|p| p == path)?;
        Some(&self.pictures[k].png)
    }

    /// Split every text node of `chapter` around its clusters that have a picture, an inline image
    /// node of the picture in each one's place, with its parent's inherited style, sized in ems.
    fn set_in(&self, chapter: &mut Chapter) {
        use unicode_segmentation::UnicodeSegmentation;
        let texts: Vec<NodeId> = chapter
            .iter_dfs()
            .filter(|&id| {
                chapter
                    .node(id)
                    .is_some_and(|n| n.role == Role::Text && !n.text.is_empty())
            })
            .collect();
        let mut styles: HashMap<(StyleId, u32, u32), StyleId> = HashMap::new();
        for id in texts {
            let Some(node) = chapter.node(id).cloned() else {
                continue;
            };
            let text = chapter.text(node.text);
            let mut pieces = Vec::new();
            let mut plain = 0;
            for (at, cluster) in text.grapheme_indices(true) {
                let Some(&k) = self.by_cluster.get(cluster) else {
                    continue;
                };
                if plain < at {
                    pieces.push(Piece::Text(plain..at));
                }
                pieces.push(Piece::Picture(k));
                plain = at + cluster.len();
            }
            if pieces.is_empty() {
                continue;
            }
            if plain < text.len() {
                pieces.push(Piece::Text(plain..text.len()));
            }
            let parent_style = node
                .parent
                .and_then(|p| chapter.node(p))
                .map_or(StyleId::DEFAULT, |p| p.style);
            let mut nodes = Vec::with_capacity(pieces.len());
            for piece in pieces {
                let new = match piece {
                    Piece::Text(range) => {
                        let mut text = Node::text(TextRange::new(
                            node.text.start + range.start as u32,
                            (range.end - range.start) as u32,
                        ));
                        text.style = node.style;
                        chapter.alloc_node(text)
                    }
                    Piece::Picture(k) => {
                        let picture = &self.pictures[k];
                        let key = (
                            parent_style,
                            picture.width.to_bits(),
                            picture.height.to_bits(),
                        );
                        let style = match styles.get(&key) {
                            Some(&style) => style,
                            None => {
                                let inherited = chapter
                                    .styles
                                    .get(parent_style)
                                    .map(crate::style::inherit_from_parent)
                                    .unwrap_or_default();
                                let style = chapter.styles.intern(ComputedStyle {
                                    display: Display::Inline,
                                    width: Length::Em(picture.width),
                                    height: Length::Em(picture.height),
                                    ..inherited
                                });
                                styles.insert(key, style);
                                style
                            }
                        };
                        let mut image = Node::new(Role::Image);
                        image.style = style;
                        let image = chapter.alloc_node(image);
                        chapter
                            .semantics
                            .set_src(image, &self.paths[k].to_string_lossy());
                        chapter.semantics.set_alt(image, &picture.cluster);
                        image
                    }
                };
                nodes.push(new);
            }
            chapter.replace_with(id, &nodes);
        }
    }
}

impl Format {
    /// Detect format from file extension.
    pub fn from_path(path: impl AsRef<Path>) -> Option<Self> {
        path.as_ref()
            .extension()
            .and_then(|e| e.to_str())
            .and_then(|ext| match ext.to_lowercase().as_str() {
                "epub" => Some(Format::Epub),
                "azw3" => Some(Format::Azw3),
                // `.pobi` is a periodical MOBI6 container.
                "mobi" | "pobi" => Some(Format::Mobi),
                // `.kfx-zip` is a multi-container KFX bundle.
                "kfx" | "kfx-zip" => Some(Format::Kfx),
                "md" | "txt" => Some(Format::Markdown),
                _ => None,
            })
    }

    /// Whether this format can be used for input/import.
    pub fn can_import(&self) -> bool {
        matches!(
            self,
            Format::Epub | Format::Azw3 | Format::Mobi | Format::Kfx
        )
    }

    /// Whether this format can be used for output/export.
    pub fn can_export(&self) -> bool {
        matches!(
            self,
            Format::Epub | Format::Kfx | Format::Markdown | Format::Azw3
        )
    }
}

impl Book {
    /// Open an ebook file, auto-detecting the format.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let format = Format::from_path(path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown file format: {}", path.display()),
            )
        })?;
        Self::open_format(path, format)
    }

    /// Open an ebook file with an explicit format.
    pub fn open_format(path: impl AsRef<Path>, format: Format) -> io::Result<Self> {
        let path = path.as_ref();
        let backend: Box<dyn Importer> = match format {
            Format::Epub => Box::new(EpubImporter::open(path)?),
            Format::Azw3 => Box::new(Azw3Importer::open(path)?),
            // `Format::Mobi` covers pure MOBI6, pure KF8, and the two
            // combined. `Azw3Importer` carries the KF8 shapes' CSS, spine and
            // per-chapter `xml:lang`; `MobiImporter` takes pure MOBI6.
            Format::Mobi => {
                let file = std::fs::File::open(path)?;
                let source: Arc<dyn crate::io::ByteSource> =
                    Arc::new(crate::io::FileSource::new(file)?);
                if crate::formats::mobi::sniff_format(&*source)?.is_kf8() {
                    Box::new(Azw3Importer::from_source(source)?)
                } else {
                    Box::new(MobiImporter::from_source(source)?)
                }
            }
            Format::Kfx => {
                // `kfx::merge` folds a `.kfx-zip` bundle into one in-memory
                // container, unifying the per-container symbol tables a
                // cross-container reference resolves through.
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("kfx-zip"))
                {
                    let bytes = crate::formats::kfx::merge::merge_kfx_zip(path)?;
                    let source = Arc::new(MemorySource::new(bytes));
                    Box::new(KfxImporter::from_source(source)?)
                } else {
                    Box::new(KfxImporter::open(path)?)
                }
            }
            Format::Markdown => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Markdown format is export-only",
                ));
            }
        };
        Ok(Self::from_importer(backend))
    }

    /// Create a Book from borrowed in-memory bytes with an explicit format,
    /// copying them into the handle. [`Book::from_vec`] takes ownership and
    /// copies nothing.
    pub fn from_bytes(data: &[u8], format: Format) -> io::Result<Self> {
        Self::from_vec(data.to_vec(), format)
    }

    /// Create a Book from owned in-memory bytes with an explicit format,
    /// taking the buffer as the handle's byte source. The entry point for
    /// stdin and other non-file sources.
    pub fn from_vec(data: Vec<u8>, format: Format) -> io::Result<Self> {
        let source: Arc<dyn crate::io::ByteSource> = Arc::new(MemorySource::new(data));
        let backend: Box<dyn Importer> = match format {
            Format::Epub => Box::new(EpubImporter::from_source(source)?),
            Format::Azw3 => Box::new(Azw3Importer::from_source(source)?),
            // `Format::Mobi` covers pure MOBI6, pure KF8 and the two combined:
            // `sniff_format` reads the PDB header and record 0 to tell them
            // apart, as the matching arm in `open_format` does.
            Format::Mobi => {
                if crate::formats::mobi::sniff_format(&*source)?.is_kf8() {
                    Box::new(Azw3Importer::from_source(source)?)
                } else {
                    Box::new(MobiImporter::from_source(source)?)
                }
            }
            Format::Kfx => Box::new(KfxImporter::from_source(source)?),
            Format::Markdown => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Markdown format is export-only",
                ));
            }
        };
        Ok(Self::from_importer(backend))
    }

    /// A Book over any [`Importer`] the caller built; [`Book::open_format`] and [`Book::from_vec`]
    /// pick one for a [`Format`].
    pub fn from_importer(backend: Box<dyn Importer>) -> Self {
        Self {
            backend,
            ir_cache: Arc::new(RwLock::new(HashMap::new())),
            meta_override: None,
            image_color_mode: crate::jxr::ColorMode::Color,
            max_workers: 0,
            glyph_pictures: None,
        }
    }

    /// Book metadata. Returns the [override][Book::set_metadata_override] when
    /// one has been installed, else the backend's parsed metadata.
    pub fn metadata(&self) -> &Metadata {
        self.meta_override
            .as_ref()
            .unwrap_or_else(|| self.backend.metadata())
    }

    /// Shadow the backend's parsed metadata with `meta` for every later
    /// [`metadata`][Book::metadata] call, leaving the source file untouched. Clone
    /// `metadata()` to keep identifier, ASIN and cover.
    pub fn set_metadata_override(&mut self, meta: Metadata) {
        self.meta_override = Some(meta);
    }

    /// How raster images are encoded into a KFX export (default `Color`).
    pub fn image_color_mode(&self) -> crate::jxr::ColorMode {
        self.image_color_mode
    }

    /// Cap the worker threads one parallel import or export stage runs at once, and with
    /// them peak memory, one job's working set each; `0` restores the platform's reported
    /// parallelism.
    pub fn set_max_workers(&mut self, workers: usize) {
        self.max_workers = workers;
        self.backend.set_max_workers(workers);
    }

    /// The worker cap in force, `0` for the platform's reported parallelism.
    /// See [`Book::set_max_workers`].
    pub fn max_workers(&self) -> usize {
        self.max_workers
    }

    /// Choose how raster images encode into a KFX export: `Grayscale` as `8bppGray` JXR,
    /// `Color` as `24bppRGB` JXR, collapsing one whose channels all match to grayscale
    /// and leaving the cover JPEG.
    pub fn set_image_color_mode(&mut self, mode: crate::jxr::ColorMode) {
        self.image_color_mode = mode;
    }

    /// Set `pictures` in the text in place of their grapheme clusters, as inline images, for every
    /// later chapter load and export, the PNGs served as assets under `glyphs/`. An empty list sets
    /// none.
    pub fn set_glyph_pictures(&mut self, pictures: Vec<GlyphPicture>) {
        self.clear_cache();
        self.glyph_pictures = (!pictures.is_empty())
            .then(|| GlyphPictures::new(pictures, self.backend.list_assets()));
    }

    /// Table of contents.
    pub fn toc(&self) -> &[TocEntry] {
        self.backend.toc()
    }

    /// Physical page-list; empty if the source states none.
    pub fn page_list(&self) -> &[TocEntry] {
        self.backend.page_list()
    }

    /// Landmarks (structural navigation points).
    pub fn landmarks(&self) -> &[Landmark] {
        self.backend.landmarks()
    }

    /// Reading order (spine).
    pub fn spine(&self) -> &[SpineEntry] {
        self.backend.spine()
    }

    /// Get the internal source path for a chapter.
    pub fn source_id(&self, id: ChapterId) -> Option<&str> {
        self.backend.source_id(id)
    }

    /// The document `<title>` for a spine chapter (see
    /// [`crate::import::Importer::chapter_title`]).
    pub fn chapter_title(&self, id: ChapterId) -> Option<&str> {
        self.backend.chapter_title(id)
    }

    /// Load raw chapter bytes.
    pub fn load_raw(&mut self, id: ChapterId) -> io::Result<Vec<u8>> {
        self.backend.load_raw(id)
    }

    /// Load a chapter as normalized IR: its HTML and any linked or inline CSS,
    /// parsed into a tree.
    pub fn load_chapter(&mut self, id: ChapterId) -> io::Result<Chapter> {
        let mut chapter = self.backend.load_chapter(id)?;
        if let Some(pictures) = &self.glyph_pictures {
            pictures.set_in(&mut chapter);
        }
        Ok(chapter)
    }

    /// Load a chapter as IR, holding each parsed chapter in an [`Arc`] cache keyed by
    /// [`ChapterId`] and cloning the handle on a repeat call.
    pub fn load_chapter_cached(&mut self, id: ChapterId) -> io::Result<Arc<Chapter>> {
        // Fast path: check read lock first
        {
            let cache = self
                .ir_cache
                .read()
                .map_err(|_| io::Error::other("IR cache lock poisoned"))?;
            if let Some(chapter) = cache.get(&id) {
                return Ok(Arc::clone(chapter));
            }
        }

        // Slow path: load chapter (no lock held during IO)
        let chapter = self.load_chapter(id)?;
        let chapter_arc = Arc::new(chapter);

        // Write to cache
        {
            let mut cache = self
                .ir_cache
                .write()
                .map_err(|_| io::Error::other("IR cache lock poisoned"))?;
            cache.insert(id, Arc::clone(&chapter_arc));
        }

        Ok(chapter_arc)
    }

    /// Load several chapters as IR with caching, one bulk `Importer::load_chapters` call
    /// for the misses, returning them in input order and stopping at the first backend error.
    pub fn load_chapters_cached(&mut self, ids: &[ChapterId]) -> io::Result<Vec<Arc<Chapter>>> {
        let misses: Vec<ChapterId> = {
            let cache = self
                .ir_cache
                .read()
                .map_err(|_| io::Error::other("IR cache lock poisoned"))?;
            let mut seen = std::collections::HashSet::new();
            ids.iter()
                .filter(|id| !cache.contains_key(id) && seen.insert(**id))
                .copied()
                .collect()
        };

        if !misses.is_empty() {
            let loaded = self.backend.load_chapters(&misses);
            let mut cache = self
                .ir_cache
                .write()
                .map_err(|_| io::Error::other("IR cache lock poisoned"))?;
            for (id, chapter) in misses.iter().zip(loaded) {
                let mut chapter = chapter?;
                if let Some(pictures) = &self.glyph_pictures {
                    pictures.set_in(&mut chapter);
                }
                cache.insert(*id, Arc::new(chapter));
            }
        }

        let cache = self
            .ir_cache
            .read()
            .map_err(|_| io::Error::other("IR cache lock poisoned"))?;
        ids.iter()
            .map(|id| {
                cache
                    .get(id)
                    .map(Arc::clone)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Chapter not found"))
            })
            .collect()
    }

    /// Clear the IR cache, freeing the memory a normalized export held.
    pub fn clear_cache(&mut self) {
        if let Ok(mut cache) = self.ir_cache.write() {
            cache.clear();
        }
    }

    /// Resolve all internal links in the book.
    pub fn resolve_links(&mut self) -> io::Result<ResolvedLinks> {
        resolve_book_links(self)
    }

    /// Index anchors for link resolution, through the format-specific
    /// importer. `resolve_links` calls this.
    pub(crate) fn index_anchors(&mut self, chapters: &[(ChapterId, Arc<Chapter>)]) {
        self.backend.index_anchors(chapters);
    }

    /// Resolve TOC hrefs through the format-specific importer, filling in an
    /// AZW3/MOBI fragment. `resolve_links` calls this.
    pub(crate) fn resolve_toc(&mut self) {
        self.backend.resolve_toc();
    }

    /// Walk the TOC entries, setting each `target` from `resolve_href`.
    /// `resolve_links` calls this.
    pub(crate) fn resolve_toc_targets(&mut self) {
        // First, collect all hrefs with their targets
        fn collect_targets(
            entries: &[TocEntry],
            backend: &dyn Importer,
            default_chapter: ChapterId,
            results: &mut Vec<Option<AnchorTarget>>,
        ) {
            for entry in entries {
                results.push(backend.resolve_toc_href(default_chapter, &entry.href));
                collect_targets(&entry.children, backend, default_chapter, results);
            }
        }

        let mut targets = Vec::new();
        collect_targets(
            self.backend.toc(),
            &*self.backend,
            ChapterId(0),
            &mut targets,
        );

        // Then apply the targets to the TOC entries
        fn apply_targets(
            entries: &mut [TocEntry],
            targets: &mut impl Iterator<Item = Option<AnchorTarget>>,
        ) {
            for entry in entries {
                entry.target = targets.next().flatten();
                apply_targets(&mut entry.children, targets);
            }
        }

        let toc = self.backend.toc_mut();
        apply_targets(toc, &mut targets.into_iter());
    }

    /// The flat sibling of [`Self::resolve_toc_targets`]: walks the page-list
    /// entries, setting each `target` from `resolve_href` to the content
    /// position the KFX exporter looks up.
    pub(crate) fn resolve_page_list_targets(&mut self) {
        let hrefs: Vec<String> = self
            .backend
            .page_list()
            .iter()
            .map(|e| e.href.clone())
            .collect();
        let targets: Vec<Option<AnchorTarget>> = hrefs
            .iter()
            .map(|href| self.backend.resolve_toc_href(ChapterId(0), href))
            .collect();
        for (entry, target) in self.backend.page_list_mut().iter_mut().zip(targets) {
            entry.target = target;
        }
    }

    /// The flat sibling of [`Self::resolve_toc_targets`] for the landmarks:
    /// walks them, setting each `target` from `resolve_toc_href`.
    pub(crate) fn resolve_landmark_targets(&mut self) {
        let hrefs: Vec<String> = self
            .backend
            .landmarks()
            .iter()
            .map(|landmark| landmark.href.clone())
            .collect();
        let targets: Vec<Option<AnchorTarget>> = hrefs
            .iter()
            .map(|href| self.backend.resolve_toc_href(ChapterId(0), href))
            .collect();
        for (landmark, target) in self.backend.landmarks_mut().iter_mut().zip(targets) {
            landmark.target = target;
        }
    }

    /// Resolve a single href through the format-specific importer.
    /// `resolve_links` calls this.
    pub(crate) fn resolve_href(&self, from_chapter: ChapterId, href: &str) -> Option<AnchorTarget> {
        self.backend.resolve_href(from_chapter, href)
    }

    /// Resolve a navigation href (TOC / page-list / landmarks), falling back to
    /// the chapter start when a `path#fragment`'s file resolves but its fragment
    /// is dead. See [`crate::import::Importer::resolve_toc_href`].
    pub fn resolve_toc_href(&self, from_chapter: ChapterId, href: &str) -> Option<AnchorTarget> {
        self.backend.resolve_toc_href(from_chapter, href)
    }

    /// The fragment id a navigation href carries in normalized export, plus
    /// whether it was stamped into content. See
    /// [`crate::import::Importer::nav_fragment`].
    pub(crate) fn nav_fragment(&self, href: &str) -> Option<(String, bool)> {
        self.backend.nav_fragment(href)
    }

    /// The source's named-style program for normalized export. See
    /// [`crate::import::Importer::stylesheet_program`].
    pub(crate) fn stylesheet_program(&mut self) -> Option<crate::import::CssProgram> {
        self.backend.stylesheet_program()
    }

    /// The axis the book states it is written along. See
    /// [`crate::import::Importer::writing_mode`].
    pub fn writing_mode(&mut self) -> crate::style::WritingMode {
        self.backend.writing_mode()
    }

    /// Load an asset by path.
    pub fn load_asset(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        match self.glyph_pictures.as_ref().and_then(|g| g.png_at(path)) {
            Some(png) => Ok(png.to_vec()),
            None => self.backend.load_asset(path),
        }
    }

    /// Load several assets, one result per input path, in parallel where the `Importer` can.
    pub fn load_assets(&mut self, paths: &[std::path::PathBuf]) -> Vec<io::Result<Vec<u8>>> {
        let Some(pictures) = &self.glyph_pictures else {
            return self.backend.load_assets(paths);
        };
        let theirs: Vec<PathBuf> = paths
            .iter()
            .filter(|p| pictures.png_at(p).is_none())
            .cloned()
            .collect();
        let mut loaded = self.backend.load_assets(&theirs).into_iter();
        paths
            .iter()
            .map(|p| match pictures.png_at(p) {
                Some(png) => Ok(png.to_vec()),
                None => loaded
                    .next()
                    .unwrap_or_else(|| Err(io::Error::other("asset not loaded"))),
            })
            .collect()
    }

    /// The same assets as the source stores them, each with its declared
    /// format. See [`crate::import::Importer::load_assets_stored`].
    pub fn load_assets_stored(
        &mut self,
        paths: &[std::path::PathBuf],
    ) -> Vec<io::Result<(Vec<u8>, Option<String>)>> {
        let Some(pictures) = &self.glyph_pictures else {
            return self.backend.load_assets_stored(paths);
        };
        let theirs: Vec<PathBuf> = paths
            .iter()
            .filter(|p| pictures.png_at(p).is_none())
            .cloned()
            .collect();
        let mut loaded = self.backend.load_assets_stored(&theirs).into_iter();
        paths
            .iter()
            .map(|p| match pictures.png_at(p) {
                Some(png) => Ok((png.to_vec(), None)),
                None => loaded
                    .next()
                    .unwrap_or_else(|| Err(io::Error::other("asset not loaded"))),
            })
            .collect()
    }

    /// List all assets.
    pub fn list_assets(&self) -> &[std::path::PathBuf] {
        match &self.glyph_pictures {
            Some(pictures) => &pictures.assets,
            None => self.backend.list_assets(),
        }
    }

    /// The authoritative asset list for a normalized EPUB export (`None`
    /// when the importer defers to the assets the content references).
    pub fn bundled_assets(&self) -> Option<Vec<std::path::PathBuf>> {
        let mut assets = self.backend.bundled_assets()?;
        if let Some(pictures) = &self.glyph_pictures {
            assets.extend(pictures.paths.iter().cloned());
        }
        Some(assets)
    }

    /// [`Self::bundled_assets`] with each entry's predicted media type and
    /// declared pixel size, without loading any of them — see
    /// [`AssetInfo`](crate::import::AssetInfo).
    pub fn asset_manifest(&mut self) -> Option<Vec<crate::import::AssetInfo>> {
        let mut manifest = self.backend.asset_manifest()?;
        if let Some(pictures) = &self.glyph_pictures {
            manifest.extend(pictures.paths.iter().map(|path| crate::import::AssetInfo {
                path: path.clone(),
                media_type: "image/png".to_string(),
                width: None,
                height: None,
            }));
        }
        Some(manifest)
    }

    /// The `@font-face` rules the CSS files declare, mapping a font family name to its
    /// file: one KFX `font` entity each.
    pub fn font_faces(&mut self) -> Vec<crate::model::FontFace> {
        self.backend.font_faces()
    }

    /// Whether an HTML-based export takes the normalized route: true for a binary source such as
    /// KFX, whose raw content is not HTML, and for a book with
    /// [glyph pictures][Book::set_glyph_pictures], which only its IR chapters hold.
    pub fn requires_normalized_export(&self) -> bool {
        self.glyph_pictures.is_some() || self.backend.requires_normalized_export()
    }

    /// The book's reading-position scale, or `None` when the source defines
    /// none. See [`crate::model::PositionMap`] and
    /// [`crate::import::Importer::position_map`].
    pub fn position_map(&mut self) -> Option<crate::model::PositionMap> {
        self.backend.position_map()
    }

    /// The source's own base text, keyed by the element ids
    /// [`Self::position_map`] places. See [`crate::model::SourceText`] and
    /// [`crate::import::Importer::source_text`].
    pub fn source_text(&mut self) -> Option<crate::model::SourceText> {
        self.backend.source_text()
    }

    /// A slice of the source's reading axis, for a source whose axis indexes
    /// its text directly. See [`crate::import::Importer::axis_slice`].
    pub fn axis_slice(
        &mut self,
        start: i64,
        end: Option<i64>,
    ) -> io::Result<Option<crate::model::AxisSlice>> {
        self.backend.axis_slice(start, end)
    }

    /// Export the book to a different format.
    pub fn export<W: Write + Seek>(&mut self, format: Format, writer: &mut W) -> io::Result<()> {
        self.export_with_progress(format, writer, &|_, _, _, _| {})
    }

    /// [`Book::export`], reporting `(phase_key, current, total, human_label)` to
    /// `on_progress`: `survey → chapters → images → finalize` for KFX, `content →
    /// resources → … → finalize` for EPUB.
    pub fn export_with_progress<W: Write + Seek>(
        &mut self,
        format: Format,
        writer: &mut W,
        on_progress: &dyn Fn(&str, usize, usize, &str),
    ) -> io::Result<()> {
        match format {
            Format::Epub => EpubExporter::new().export_with_progress(self, writer, on_progress),
            Format::Kfx => KfxExporter::new().export_with_progress(self, writer, on_progress),
            Format::Markdown => MarkdownExporter::new().export(self, writer),
            Format::Azw3 => Azw3Exporter::new().export(self, writer),
            Format::Mobi => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{:?} export is not supported", format),
            )),
        }
    }
}

impl TocEntry {
    pub fn new(title: impl Into<String>, href: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            href: href.into(),
            children: Vec::new(),
            play_order: None,
            target: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-document EPUB 3 with `body` as its document's body.
    fn epub_of(body: &str) -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let mut put = |name: &str, data: &str| {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        };
        put("mimetype", "application/epub+zip");
        put(
            "META-INF/container.xml",
            r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        );
        put(
            "content.opf",
            r#"<?xml version="1.0"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">urn:uuid:5f1d1a7e-2b3c-4d5e-8f90-a1b2c3d4e5f6</dc:identifier><dc:title>Pictures</dc:title><dc:language>en</dc:language></metadata><manifest><item id="c" href="c.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="c"/></spine></package>"#,
        );
        put(
            "c.xhtml",
            &format!(
                r#"<?xml version="1.0" encoding="utf-8"?><html xmlns="http://www.w3.org/1999/xhtml"><head><title>c</title></head><body>{body}</body></html>"#
            ),
        );
        zip.finish().unwrap().into_inner()
    }

    /// A 4×4 grey PNG.
    fn grey_png() -> Vec<u8> {
        use image::codecs::png::PngEncoder;
        use image::{ExtendedColorType, ImageEncoder};
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&[200u8; 4 * 4 * 3], 4, 4, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn grinning() -> GlyphPicture {
        GlyphPicture {
            cluster: "😀".to_string(),
            png: grey_png(),
            width: 1.0,
            height: 1.0,
        }
    }

    #[test]
    fn glyph_pictures_take_the_place_of_their_clusters() {
        let epub = epub_of(r#"<p style="font-size: 2em">Hi 😀 there😀</p>"#);
        let mut book = Book::from_bytes(&epub, Format::Epub).unwrap();
        book.set_glyph_pictures(vec![grinning()]);
        let id = book.spine()[0].id;
        let chapter = book.load_chapter(id).unwrap();
        let para = chapter
            .iter_dfs()
            .find(|&n| chapter.node(n).unwrap().role == Role::Paragraph)
            .unwrap();
        let children: Vec<NodeId> = chapter.children(para).collect();
        let shape: Vec<String> = children
            .iter()
            .map(|&k| {
                let n = chapter.node(k).unwrap();
                match n.role {
                    Role::Text => chapter.text(n.text).to_string(),
                    Role::Image => format!("[{}]", chapter.semantics.alt(k).unwrap()),
                    role => format!("{role:?}"),
                }
            })
            .collect();
        assert_eq!(shape, ["Hi ", "[😀]", " there", "[😀]"]);

        let image = children[1];
        assert_eq!(chapter.semantics.src(image), Some("glyphs/glyph-1f600.png"));
        let style = chapter
            .styles
            .get(chapter.node(image).unwrap().style)
            .unwrap();
        let para_style = chapter
            .styles
            .get(chapter.node(para).unwrap().style)
            .unwrap();
        assert_eq!(style.display, Display::Inline);
        assert_eq!(
            (style.width, style.height),
            (Length::Em(1.0), Length::Em(1.0))
        );
        assert_eq!(
            style.font_size, para_style.font_size,
            "inherited from the paragraph"
        );

        let path = PathBuf::from("glyphs/glyph-1f600.png");
        assert!(book.list_assets().contains(&path));
        assert_eq!(book.load_asset(&path).unwrap(), grey_png());
        assert_eq!(
            book.load_assets(std::slice::from_ref(&path))[0]
                .as_ref()
                .unwrap(),
            &grey_png()
        );
        assert!(book.requires_normalized_export());

        book.set_glyph_pictures(Vec::new());
        assert!(!book.list_assets().contains(&path));
        let chapter = book.load_chapter(id).unwrap();
        assert!(
            !chapter
                .iter_dfs()
                .any(|n| chapter.node(n).unwrap().role == Role::Image)
        );
    }

    #[test]
    fn glyph_pictures_export_to_kfx_as_inline_images() {
        use crate::formats::kfx::ion::IonValue;
        use crate::formats::kfx::symbols::KfxSymbol;
        fn inline_images(ion: &IonValue) -> usize {
            let is = |fields: &[(u64, IonValue)], id: KfxSymbol, value: KfxSymbol| {
                fields.iter().any(|(f, v)| {
                    *f == id as u64 && matches!(v, IonValue::Symbol(s) if *s == value as u64)
                })
            };
            match ion {
                IonValue::Struct(fields) => {
                    let own = is(fields, KfxSymbol::Type, KfxSymbol::Image)
                        && is(fields, KfxSymbol::Render, KfxSymbol::Inline);
                    usize::from(own) + fields.iter().map(|(_, v)| inline_images(v)).sum::<usize>()
                }
                IonValue::List(items) => items.iter().map(inline_images).sum(),
                IonValue::Annotated(_, inner) => inline_images(inner),
                _ => 0,
            }
        }
        let epub = epub_of("<p>😀😀</p><p>Hi 😀</p>");
        let mut book = Book::from_bytes(&epub, Format::Epub).unwrap();
        book.set_glyph_pictures(vec![grinning()]);
        let mut kfx = std::io::Cursor::new(Vec::new());
        book.export(Format::Kfx, &mut kfx).unwrap();
        let data = crate::formats::kfx::loader::load(&kfx.into_inner()).unwrap();
        let images: usize = data
            .by_type
            .values()
            .flat_map(|fragments| fragments.values())
            .map(inline_images)
            .sum();
        assert_eq!(images, 3);
        let resources = data
            .by_type
            .get(&(KfxSymbol::ExternalResource as u64))
            .map_or(0, |fragments| fragments.len());
        assert_eq!(resources, 1, "one resource serves every occurrence");
    }

    #[test]
    fn a_sort_key_survives_a_reordering_of_the_same_name() {
        assert!(sort_key_survives("Doe, Jane", "Jane Doe"));
        assert!(sort_key_survives("JANE DOE", "Jane Doe"));
        assert!(sort_key_survives("太宰治", "太宰 治"));
        assert!(sort_key_survives("Le Guin, Ursula K.", "Ursula K. Le Guin"));
        assert!(!sort_key_survives("Jane Doe", "Jane Roe"));
        assert!(!sort_key_survives("太宰治", "夏目漱石"));
    }

    #[test]
    fn names_join_by_script() {
        let v = |r: &[&str]| r.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(join_names(&v(&["Ann Writer"])), "Ann Writer");
        assert_eq!(
            join_names(&v(&["Ann Writer", "Bo Cowriter"])),
            "Ann Writer & Bo Cowriter"
        );
        assert_eq!(
            join_names(&v(&["春野一郎", "秋山次郎"])),
            "春野一郎、秋山次郎"
        );
        assert_eq!(
            join_names(&v(&["春野一郎", "Ann Writer"])),
            "春野一郎 & Ann Writer"
        );
        assert_eq!(join_names(&[]), "");
    }

    #[test]
    fn roles_agree_as_sets_with_none_reading_as_author() {
        let v = |r: &[&str]| r.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(roles_agree(&v(&[]), &v(&["aut"])));
        assert!(roles_agree(&v(&[" AUT "]), &v(&["aut"])));
        assert!(roles_agree(&v(&["dto", "aut"]), &v(&["aut", "dto", "aut"])));
        assert!(!roles_agree(&v(&[]), &v(&["ill"])));
        assert!(!roles_agree(&v(&["aut", "ill"]), &v(&["aut"])));
    }

    #[test]
    fn creator_sort_keys_run_to_the_last_creator_that_states_one() {
        let keyed = |name: &str, key: Option<&str>| Contributor {
            file_as: key.map(str::to_string),
            ..Contributor::named(name)
        };
        let mut m = Metadata {
            creators: vec![
                keyed("山田 太郎", Some("ヤマダ タロウ")),
                keyed("絵師 花子", None),
                keyed("ほか", Some("ホカ")),
                keyed("末尾", None),
            ],
            ..Default::default()
        };
        assert_eq!(
            m.creator_sort_keys(),
            ["ヤマダ タロウ", "絵師 花子", "ホカ"],
            "an inner gap takes the name; the unkeyed tail is left off"
        );
        m.creators.iter_mut().for_each(|c| c.file_as = None);
        assert!(m.creator_sort_keys().is_empty());
        assert_eq!(
            m.creator_names(),
            ["山田 太郎", "絵師 花子", "ほか", "末尾"]
        );
    }

    #[test]
    fn metadata_override_shadows_backend_keeps_other_fields() {
        let bytes = std::fs::read("tests/fixtures/[太宰 治] 人間失格.epub").unwrap();
        let mut book = Book::from_bytes(&bytes, Format::Epub).unwrap();

        let backend_lang = book.metadata().language.clone();
        assert_ne!(book.metadata().title, "SHADOWED", "fixture sanity");

        let mut over = book.metadata().clone();
        over.title = "SHADOWED".into();
        book.set_metadata_override(over);

        // `metadata` reads the override's title and the backend's language.
        assert_eq!(book.metadata().title, "SHADOWED");
        assert_eq!(book.metadata().language, backend_lang);
    }
}
