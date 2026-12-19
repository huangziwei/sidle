use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use bokai::formats::epub::{self as epub, EpubPackage, MemberRole};
use bokai::validate::Severity;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::library::db::{self, BookRow};
use crate::library::source::{self, Source};

#[derive(Debug, Clone, Serialize)]
pub struct MemberInfo {
    pub path: String,
    pub id: Option<String>,
    pub media_type: Option<String>,
    pub role: &'static str,
    pub spine_index: Option<usize>,
    pub label: Option<String>,
    pub size: usize,
    pub text: bool,
}

impl From<epub::Member> for MemberInfo {
    fn from(m: epub::Member) -> Self {
        Self {
            path: m.path,
            id: m.id,
            media_type: m.media_type,
            role: m.role.as_str(),
            spine_index: m.spine_index,
            label: m.label,
            size: m.size,
            text: m.text,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FindingInfo {
    pub check: &'static str,
    pub rule: String,
    pub severity: &'static str,
    pub location: String,
    pub message: String,
    pub member: Option<String>,
    pub line: Option<u32>,
    pub fix_action: Option<String>,
    pub fix_detail: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Operation {
    RenameClass {
        from: String,
        to: String,
    },
    RemoveUnusedCss,
    Beautify {
        member: Option<String>,
    },
    SplitDocument {
        member: String,
        line: usize,
        col: usize,
    },
    MergeWithNext {
        member: String,
    },
    UpgradeEpub3,
}

impl Operation {
    pub fn describe(&self) -> String {
        match self {
            Operation::RenameClass { from, to } => format!("rename class {from} to {to}"),
            Operation::RemoveUnusedCss => "remove unused CSS".to_string(),
            Operation::Beautify { member: Some(m) } => format!("beautify {m}"),
            Operation::Beautify { member: None } => "beautify every text member".to_string(),
            Operation::SplitDocument { member, line, .. } => {
                format!("split {member} at line {line}")
            }
            Operation::MergeWithNext { member } => format!("merge the next document into {member}"),
            Operation::UpgradeEpub3 => "upgrade to EPUB 3".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MemberText {
    pub path: String,
    pub media_type: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub operation: String,
    pub changed: Vec<MemberText>,
    pub added: Vec<MemberText>,
    pub removed: Vec<String>,
    pub notes: Vec<String>,
}

pub struct EpubSession {
    book_id: i64,
    path: String,
    package: EpubPackage,
    dirty: BTreeSet<String>,
}

impl EpubSession {
    pub fn open(book: &BookRow) -> Result<Self> {
        let (source, path) = source::of(book)?;
        if source != Source::Epub {
            anyhow::bail!(
                "text editing writes to an EPUB source; this is a {}-source book",
                source.as_str()
            );
        }
        let bytes = std::fs::read(&path).with_context(|| format!("read {path}"))?;
        Self::from_bytes(book.id, path, &bytes)
    }

    pub fn from_bytes(book_id: i64, path: String, bytes: &[u8]) -> Result<Self> {
        let package = EpubPackage::parse(bytes).with_context(|| format!("open {path}"))?;
        Ok(Self {
            book_id,
            path,
            package,
            dirty: BTreeSet::new(),
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn members(&self) -> Result<Vec<MemberInfo>> {
        Ok(epub::members(&self.package)
            .context("read the package manifest")?
            .into_iter()
            .map(MemberInfo::from)
            .collect())
    }

    pub fn opf_path(&self) -> Result<String> {
        self.package
            .opf_path()
            .context("locate the package document")
    }

    pub fn read(&self, member: &str) -> Result<&[u8]> {
        self.package
            .get(member)
            .with_context(|| format!("no member {member} in {}", self.path))
    }

    pub fn read_text(&self, member: &str) -> Result<String> {
        Ok(decode(self.read(member)?))
    }

    pub fn write_text(&mut self, member: &str, text: &str) -> Result<()> {
        self.write_bytes(member, text.as_bytes().to_vec())
    }

    pub fn write_bytes(&mut self, member: &str, bytes: Vec<u8>) -> Result<()> {
        if !self.package.replace(member, bytes) {
            anyhow::bail!("no member {member} in {}; add it instead", self.path);
        }
        self.dirty.insert(member.to_string());
        Ok(())
    }

    pub fn add(&mut self, member: &str, media_type: &str, bytes: Vec<u8>) -> Result<String> {
        self.package.set(member, bytes);
        let opf = self.opf_path()?;
        let id = epub::add_manifest_item(&mut self.package, member, media_type)
            .with_context(|| format!("register {member} in the manifest"))?;
        self.dirty.insert(member.to_string());
        self.dirty.insert(opf);
        Ok(id)
    }

    pub fn remove(&mut self, member: &str) -> Result<()> {
        if !self.package.remove(member) {
            anyhow::bail!("no member {member} in {}", self.path);
        }
        self.dirty.remove(member);
        self.dirty.insert(self.opf_path()?);
        Ok(())
    }

    pub fn apply(&mut self, op: &Operation) -> Result<Outcome> {
        let pkg = &mut self.package;
        let changes = match op {
            Operation::RenameClass { from, to } => epub::rename_class(pkg, from, to),
            Operation::RemoveUnusedCss => epub::remove_unused_css(pkg),
            Operation::Beautify { member } => epub::beautify(pkg, member.as_deref()),
            Operation::SplitDocument { member, line, col } => {
                epub::split_document(pkg, member, *line, *col)
            }
            Operation::MergeWithNext { member } => epub::merge_with_next(pkg, member),
            Operation::UpgradeEpub3 => epub::upgrade_to_epub3(pkg),
        }
        .with_context(|| op.describe())?;
        let mut outcome = Outcome {
            operation: op.describe(),
            changed: Vec::new(),
            added: Vec::new(),
            removed: changes.removed.clone(),
            notes: changes.notes.clone(),
        };
        for path in &changes.changed {
            self.dirty.insert(path.clone());
            outcome.changed.push(MemberText {
                path: path.clone(),
                media_type: None,
                text: self.read_text(path)?,
            });
        }
        for (path, media_type) in &changes.added {
            self.dirty.insert(path.clone());
            outcome.added.push(MemberText {
                path: path.clone(),
                media_type: Some(media_type.clone()),
                text: self.read_text(path)?,
            });
        }
        for path in &changes.removed {
            self.dirty.remove(path);
        }
        Ok(outcome)
    }

    pub fn dirty(&self) -> Vec<String> {
        self.dirty.iter().cloned().collect()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        self.package.to_bytes().context("repackage the EPUB")
    }

    pub fn validate(&self) -> Result<Vec<FindingInfo>> {
        let bytes = self.to_bytes()?;
        Ok(findings_of(&bytes, &self.member_names()))
    }

    pub fn save(&mut self, conn: &Connection) -> Result<Vec<String>> {
        if self.dirty.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = self.to_bytes()?;
        source::commit(conn, self.book_id, Source::Epub, &self.path, &bytes)?;
        Ok(std::mem::take(&mut self.dirty).into_iter().collect())
    }

    fn member_names(&self) -> Vec<String> {
        self.package.names().map(str::to_string).collect()
    }
}

pub fn member_bytes(source_path: &str, member: &str) -> Result<Vec<u8>> {
    let bytes = std::fs::read(source_path).with_context(|| format!("read {source_path}"))?;
    epub::edit::read_member(&bytes, member)
        .with_context(|| format!("open {source_path}"))?
        .with_context(|| format!("no member {member} in {source_path}"))
}

pub fn member_text(source_path: &str, member: &str) -> Result<String> {
    Ok(decode(&member_bytes(source_path, member)?))
}

pub fn validate_file(source_path: &str) -> Result<Vec<FindingInfo>> {
    let bytes = std::fs::read(source_path).with_context(|| format!("read {source_path}"))?;
    let names: Vec<String> = EpubPackage::parse(&bytes)
        .map(|p| p.names().map(str::to_string).collect())
        .unwrap_or_default();
    Ok(findings_of(&bytes, &names))
}

pub fn media_type_for(member: &str) -> Option<&'static str> {
    let ext = member.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "xhtml" | "html" | "htm" => "application/xhtml+xml",
        "css" => "text/css",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ncx" => "application/x-dtbncx+xml",
        "js" => "application/javascript",
        "xml" => "application/xml",
        "txt" => "text/plain",
        _ => return None,
    })
}

pub fn role_is_text(role: MemberRole) -> bool {
    !matches!(
        role,
        MemberRole::Image | MemberRole::Font | MemberRole::Audio | MemberRole::Video
    )
}

pub fn decode(bytes: &[u8]) -> String {
    let bytes = epub::strip_bom(bytes);
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units = bytes.chunks_exact(2).map(|c| unit([c[0], c[1]]));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn findings_of(bytes: &[u8], members: &[String]) -> Vec<FindingInfo> {
    bokai::validate::source::validate(bytes)
        .findings
        .into_iter()
        .map(|f| {
            let (member, line) = locate(&f.location, members);
            FindingInfo {
                check: f.check,
                rule: f.rule,
                severity: match f.severity {
                    Severity::Error => "error",
                    Severity::Warning => "warning",
                    Severity::Info => "info",
                },
                location: f.location,
                message: f.message,
                member,
                line,
                fix_action: f.fix.as_ref().map(|h| h.action.clone()),
                fix_detail: f.fix.map(|h| h.detail),
            }
        })
        .collect()
}

fn locate(location: &str, members: &[String]) -> (Option<String>, Option<u32>) {
    let is_member = |s: &str| members.iter().any(|m| m == s);
    if is_member(location) {
        return (Some(location.to_string()), None);
    }
    if let Some((path, line)) = location.rsplit_once(':')
        && is_member(path)
    {
        return (Some(path.to_string()), line.trim().parse().ok());
    }
    (None, None)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Flattened {
    pub sheets: Vec<String>,
    pub generated_classes: usize,
    pub producer: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Candidate {
    pub id: i64,
    pub title: String,
    pub author: String,
    pub series_name: Option<String>,
    pub series_index: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffInfo {
    pub document: String,
    pub text: String,
    pub property: String,
    pub before: String,
    pub after: String,
    pub count: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RestoreReport {
    pub reference: String,
    pub documents: Vec<String>,
    pub classes: BTreeMap<String, String>,
    pub residual: Vec<String>,
    pub residual_css: String,
    pub diffs: Vec<DiffInfo>,
    pub material: usize,
    pub written: bool,
    pub blocked: Option<String>,
}

pub fn flattened(book: &BookRow) -> Result<Option<Flattened>> {
    let (source, path) = source::of(book)?;
    if source != Source::Epub {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_context(|| format!("read {path}"))?;
    let found = bokai::formats::epub::flattened_styles(&bytes)
        .map_err(|e| anyhow::anyhow!("inspect the stylesheets: {e}"))?;
    Ok(found.map(|f| Flattened {
        sheets: f.sheets,
        generated_classes: f.generated_classes,
        producer: f.producer,
    }))
}

pub fn candidates(conn: &Connection, book: &BookRow) -> Result<Vec<Candidate>> {
    let mut rows: Vec<(u8, f64, BookRow)> = Vec::new();
    for row in db::list_books(conn)? {
        if row.id == book.id {
            continue;
        }
        let Ok((Source::Epub, _)) = source::of(&row) else {
            continue;
        };
        let same_series = book.series_name.is_some() && row.series_name == book.series_name;
        let same_author = !book.author.is_empty()
            && row.author.eq_ignore_ascii_case(&book.author)
            && row.publisher == book.publisher;
        if !same_series && !same_author {
            continue;
        }
        if flattened(&row).ok().flatten().is_some() {
            continue;
        }
        let distance = match (book.series_index, row.series_index) {
            (Some(a), Some(b)) if same_series => (a - b).abs(),
            _ => f64::MAX,
        };
        rows.push((u8::from(!same_series), distance, row));
    }
    rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.2.title.cmp(&b.2.title))
    });
    Ok(rows
        .into_iter()
        .map(|(_, _, r)| Candidate {
            id: r.id,
            title: r.title,
            author: r.author,
            series_name: r.series_name,
            series_index: r.series_index,
        })
        .collect())
}

pub fn restore(
    conn: &Connection,
    book: &BookRow,
    reference: &BookRow,
    write: bool,
    force: bool,
    out: Option<&std::path::Path>,
) -> Result<RestoreReport> {
    let (source, path) = source::of(book)?;
    if source != Source::Epub {
        anyhow::bail!("only an EPUB source has stylesheets to restore");
    }
    let (ref_source, ref_path) = source::of(reference)?;
    if ref_source != Source::Epub {
        anyhow::bail!("the reference must be an EPUB source");
    }
    let bytes = std::fs::read(&path).with_context(|| format!("read {path}"))?;
    let ref_bytes = std::fs::read(&ref_path).with_context(|| format!("read {ref_path}"))?;
    let restored = bokai::formats::epub::restore_styles(&bytes, &ref_bytes)
        .map_err(|e| anyhow::anyhow!("restore the stylesheets: {e}"))?;
    if let Some(out) = out {
        std::fs::write(out, &restored.bytes).with_context(|| format!("write {}", out.display()))?;
    }
    let material = restored.material_diffs();
    let blocked = (write && !force && material > 0).then(|| {
        format!(
            "{material} computed-style change(s) would alter the rendering; the reference may follow another template revision. Apply anyway with force."
        )
    });
    let written = write && blocked.is_none();
    if written {
        source::commit(conn, book.id, Source::Epub, &path, &restored.bytes)?;
    }
    Ok(RestoreReport {
        reference: reference.title.clone(),
        documents: restored.documents,
        classes: restored.classes,
        residual: restored.residual,
        residual_css: restored.residual_css,
        diffs: restored
            .diffs
            .into_iter()
            .map(|d| DiffInfo {
                document: d.document,
                text: d.text,
                property: d.property,
                before: d.before,
                after: d.after,
                count: d.count,
            })
            .collect(),
        material,
        written,
        blocked,
    })
}

/// The size of the pictures drawn from colour faces, in pixels per em.
const PICTURE_PPEM: u16 = 160;

/// The largest font file a face with cubic outlines embeds whole from.
const MAX_WHOLE_FACE: usize = 8 << 20;

/// A grapheme cluster of a book's text and how often it occurs.
#[derive(Debug, Clone, Serialize)]
pub struct GlyphCluster {
    pub text: String,
    pub count: usize,
    /// The cluster's code points, as `U+1F44B U+1F3FD`.
    pub code_points: String,
}

/// How an installed face draws a book's clusters on a Kindle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Embedding {
    /// Its outlines, cut down to the glyphs its clusters reach, in the EPUB.
    Subset,
    /// The whole face, embedded in the EPUB.
    Whole,
    /// A picture of each cluster from its colour art, in the KFX only ([`kindle_pictures`]).
    Pictures,
}

/// An installed face and the clusters it is to draw.
#[derive(Debug, Clone, Serialize)]
pub struct PlannedFace {
    /// The installed family.
    pub family: String,
    /// The font file on this computer.
    pub path: String,
    pub index: u32,
    pub embedding: Embedding,
    pub clusters: Vec<GlyphCluster>,
    #[serde(skip)]
    post_script_name: String,
    #[serde(skip)]
    id: fontdb::ID,
}

/// The installed faces that draw the characters of a book no Kindle font
/// draws and no face the book ships draws either.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GlyphPlan {
    pub faces: Vec<PlannedFace>,
    /// Clusters no installed face draws.
    pub unresolved: Vec<GlyphCluster>,
    /// The book's font members that draw nothing on a Kindle, which an embedding removes.
    pub inert: Vec<String>,
}

/// A member an embedding added to a book: a font or the stylesheet.
#[derive(Debug, Clone, Serialize)]
pub struct AddedMember {
    pub member: String,
    pub media_type: String,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmbedReport {
    pub plan: GlyphPlan,
    pub added: Vec<AddedMember>,
    pub removed: Vec<String>,
    pub notes: Vec<String>,
    pub written: bool,
}

/// Which installed faces draw the characters of `book` that no Kindle font
/// draws.
pub fn glyph_plan(book: &BookRow) -> Result<GlyphPlan> {
    let (_, pkg) = epub_source(book)?;
    Ok(plan_glyphs(&pkg)?.0)
}

/// Pictures of the clusters of the EPUB at `epub` that [`glyph_plan`] gives to colour faces,
/// drawn from those faces, for [`bokai::Book::set_glyph_pictures`]. A cluster its face draws
/// no picture of is left out.
pub fn kindle_pictures(epub: &std::path::Path) -> Result<Vec<bokai::GlyphPicture>> {
    let bytes = std::fs::read(epub).with_context(|| format!("read {}", epub.display()))?;
    let pkg = EpubPackage::parse(&bytes).with_context(|| format!("open {}", epub.display()))?;
    let (plan, fonts) = plan_glyphs(&pkg)?;
    let mut pictures = Vec::new();
    for face in plan
        .faces
        .iter()
        .filter(|f| f.embedding == Embedding::Pictures)
    {
        let clusters: Vec<String> = face.clusters.iter().map(|c| c.text.clone()).collect();
        let drawn = fonts
            .with_face_data(face.id, |data, index| {
                bokai::font::color_pictures(data, index, &clusters, PICTURE_PPEM)
            })
            .with_context(|| format!("read {}", face.path))?
            .with_context(|| format!("draw {} from {}", face.family, face.path))?;
        let em = f32::from(drawn.ppem);
        for (cluster, picture) in clusters.into_iter().zip(drawn.pictures) {
            if let Some(picture) = picture {
                pictures.push(bokai::GlyphPicture {
                    cluster,
                    png: picture.png,
                    width: picture.width as f32 / em,
                    height: drawn.height as f32 / em,
                });
            }
        }
    }
    Ok(pictures)
}

/// Embeds the outline faces [`glyph_plan`] finds into `book`'s source, each cut down to the
/// characters it draws, and removes the book's fonts that draw nothing on a Kindle. The result
/// goes to `out` when given, and replaces the source when `write`.
pub fn embed_fonts(
    conn: &Connection,
    book: &BookRow,
    write: bool,
    out: Option<&std::path::Path>,
) -> Result<EmbedReport> {
    let (path, mut pkg) = epub_source(book)?;
    let (plan, fonts) = plan_glyphs(&pkg)?;
    let mut faces = Vec::new();
    for face in &plan.faces {
        if face.embedding == Embedding::Pictures {
            continue;
        }
        let clusters: Vec<String> = face.clusters.iter().map(|c| c.text.clone()).collect();
        let (family, file_name) = embedded_names(face);
        let data = fonts
            .with_face_data(face.id, |data, index| {
                face_data(data, index, face.embedding, &clusters, &family)
            })
            .with_context(|| format!("read {}", face.path))?
            .with_context(|| format!("embed {} from {}", face.family, face.path))?;
        faces.push(epub::FaceEmbed {
            family,
            file_name,
            data,
            clusters,
        });
    }
    let changes = if faces.is_empty() {
        epub::Changes::default()
    } else {
        epub::embed_fonts(&mut pkg, &faces).context("embed the fonts")?
    };
    let removal =
        epub::remove_fonts(&mut pkg, &plan.inert).context("remove fonts that draw nothing")?;
    let bytes = pkg.to_bytes().context("repackage the EPUB")?;
    if let Some(out) = out {
        std::fs::write(out, &bytes).with_context(|| format!("write {}", out.display()))?;
    }
    let written = write && !(changes.is_empty() && removal.is_empty());
    if written {
        source::commit(conn, book.id, Source::Epub, &path, &bytes)?;
    }
    let added = changes
        .added
        .iter()
        .map(|(member, media_type)| AddedMember {
            member: member.clone(),
            media_type: media_type.clone(),
            size: pkg.get(member).map_or(0, <[u8]>::len),
        })
        .collect();
    let mut notes = changes.notes;
    notes.extend(removal.notes);
    Ok(EmbedReport {
        plan,
        added,
        removed: removal.removed,
        notes,
        written,
    })
}

fn epub_source(book: &BookRow) -> Result<(String, EpubPackage)> {
    let (source, path) = source::of(book)?;
    if source != Source::Epub {
        anyhow::bail!(
            "fonts are embedded in an EPUB source; this is a {}-source book",
            source.as_str()
        );
    }
    let bytes = std::fs::read(&path).with_context(|| format!("read {path}"))?;
    let pkg = EpubPackage::parse(&bytes).with_context(|| format!("open {path}"))?;
    Ok((path, pkg))
}

/// The plan for `pkg`, and the fonts installed on this computer that its faces
/// index: none when every cluster has a Kindle font or a face the book ships.
fn plan_glyphs(pkg: &EpubPackage) -> Result<(GlyphPlan, fontdb::Database)> {
    let mut fonts = fontdb::Database::new();
    let inert = epub::fonts_drawing_nothing(pkg, bokai::formats::kfx::device_glyphs::draws_from)
        .context("read the book's fonts")?;
    let clusters = epub::uncovered_clusters(
        pkg,
        bokai::formats::kfx::device_glyphs::draws_cluster,
        bokai::formats::kfx::device_glyphs::draws_with,
    )
    .context("read the book's text")?;
    if clusters.is_empty() {
        let plan = GlyphPlan {
            inert,
            ..GlyphPlan::default()
        };
        return Ok((plan, fonts));
    }
    fonts.load_system_fonts();
    let texts: Vec<&str> = clusters.iter().map(|c| c.text.as_str()).collect();
    let mut css = String::new();
    for m in epub::members(pkg).context("read the package manifest")? {
        if m.role == MemberRole::Style
            && let Some(bytes) = pkg.get(&m.path)
        {
            css.push_str(&decode(bytes));
            css.push('\n');
        }
    }
    let named = named_families(&css);
    let mut ids = Vec::new();
    let mut candidates = Vec::new();
    for info in fonts.faces() {
        let found = fonts
            .with_face_data(info.id, |data, index| {
                installed_face(info, data, index, &texts, &named)
            })
            .flatten();
        if let Some(found) = found {
            ids.push(info.id);
            candidates.push(found);
        }
    }
    let (picks, unresolved) = resolve(&texts, &candidates);
    let plan = GlyphPlan {
        faces: picks
            .into_iter()
            .map(|(i, covered)| {
                let c = &candidates[i];
                PlannedFace {
                    family: c.family.clone(),
                    path: c.path.clone(),
                    index: c.index,
                    embedding: match c.kind {
                        Kind::Color => Embedding::Pictures,
                        Kind::TrueType => Embedding::Subset,
                        Kind::Cff => Embedding::Whole,
                    },
                    clusters: covered
                        .iter()
                        .map(|&k| glyph_cluster(&clusters[k]))
                        .collect(),
                    post_script_name: c.post_script_name.clone(),
                    id: ids[i],
                }
            })
            .collect(),
        unresolved: unresolved
            .iter()
            .map(|&k| glyph_cluster(&clusters[k]))
            .collect(),
        inert,
    };
    Ok((plan, fonts))
}

fn glyph_cluster(cluster: &epub::TextCluster) -> GlyphCluster {
    GlyphCluster {
        text: cluster.text.clone(),
        count: cluster.count,
        code_points: cluster
            .text
            .chars()
            .map(|c| format!("U+{:04X}", u32::from(c)))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The families stylesheet text names in `font-family` declarations,
/// lowercase.
fn named_families(css: &str) -> BTreeSet<String> {
    let lower = css.to_lowercase();
    let mut out = BTreeSet::new();
    for (at, _) in lower.match_indices("font-family") {
        let Some(value) = lower[at + "font-family".len()..]
            .trim_start()
            .strip_prefix(':')
        else {
            continue;
        };
        let end = value.find([';', '}']).unwrap_or(value.len());
        for name in value[..end].replace("!important", "").split(',') {
            let name = name.trim().trim_matches(['"', '\'']).trim();
            if !name.is_empty() {
                out.insert(name.to_string());
            }
        }
    }
    out
}

/// How a face draws, to the resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Colour bitmaps.
    Color,
    /// Quadratic outlines, which are cut down to the glyphs a book needs.
    TrueType,
    /// Cubic outlines, which go into a book whole.
    Cff,
}

/// An installed face that draws some of a book's undrawable clusters.
#[derive(Debug, Clone)]
struct InstalledFace {
    family: String,
    path: String,
    index: u32,
    post_script_name: String,
    kind: Kind,
    /// The size of the font file holding the face.
    bytes: usize,
    upright: bool,
    /// How far the face's weight is from regular (400).
    weight_gap: u16,
    /// Whether the book's stylesheets name the family.
    named: bool,
    /// The clusters it draws, as indexes into the book's list.
    covers: Vec<usize>,
}

/// The installed face `info` as a candidate for `texts`, when it draws one of
/// them. Faces of hidden families (named with a leading dot, the system's
/// own) and faces with neither colour bitmaps nor outlines are passed over.
fn installed_face(
    info: &fontdb::FaceInfo,
    data: &[u8],
    index: u32,
    texts: &[&str],
    named: &BTreeSet<String>,
) -> Option<InstalledFace> {
    let face = bokai::font::Face::parse(data, index)?;
    let family = face
        .family()
        .or_else(|| info.families.first().map(|(f, _)| f.clone()))?;
    if family.starts_with('.') {
        return None;
    }
    let kind = if face.has_color_bitmaps() {
        Kind::Color
    } else {
        match face.outlines() {
            bokai::font::Outlines::TrueType => Kind::TrueType,
            bokai::font::Outlines::Cff => Kind::Cff,
            bokai::font::Outlines::None => return None,
        }
    };
    let covers: Vec<usize> = texts
        .iter()
        .enumerate()
        .filter(|(_, t)| face.covers_cluster(t))
        .map(|(k, _)| k)
        .collect();
    if covers.is_empty() {
        return None;
    }
    let path = match &info.source {
        fontdb::Source::File(p) | fontdb::Source::SharedFile(p, _) => p.display().to_string(),
        fontdb::Source::Binary(_) => String::new(),
    };
    Some(InstalledFace {
        named: named.contains(&family.to_lowercase()),
        family,
        path,
        index,
        post_script_name: info.post_script_name.clone(),
        kind,
        bytes: data.len(),
        upright: info.style == fontdb::Style::Normal,
        weight_gap: info.weight.0.abs_diff(400),
        covers,
    })
}

/// Which candidates draw which clusters, and the clusters none draws. Emoji go to colour faces
/// first, the rest to outline faces (TrueType, or cubic within [`MAX_WHOLE_FACE`]); each pass
/// takes the best face by [`preference`] drawing an unassigned cluster, until none does.
fn resolve(texts: &[&str], candidates: &[InstalledFace]) -> (Vec<(usize, Vec<usize>)>, Vec<usize>) {
    let mut picks = Vec::new();
    let emoji: BTreeSet<usize> = (0..texts.len())
        .filter(|&k| bokai::text::is_emoji(texts[k]))
        .collect();
    let mut left = emoji.clone();
    take_faces(candidates, |c| c.kind == Kind::Color, &mut left, &mut picks);
    left.extend((0..texts.len()).filter(|k| !emoji.contains(k)));
    let outlined = |c: &InstalledFace| match c.kind {
        Kind::Color => false,
        Kind::TrueType => true,
        Kind::Cff => c.bytes <= MAX_WHOLE_FACE,
    };
    take_faces(candidates, outlined, &mut left, &mut picks);
    (picks, left.into_iter().collect())
}

fn take_faces(
    candidates: &[InstalledFace],
    eligible: impl Fn(&InstalledFace) -> bool,
    left: &mut BTreeSet<usize>,
    picks: &mut Vec<(usize, Vec<usize>)>,
) {
    loop {
        let best = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| eligible(c))
            .map(|(i, c)| (i, c.covers.iter().filter(|k| left.contains(k)).count()))
            .filter(|&(_, gain)| gain > 0)
            .max_by(|&(a, a_gain), &(b, b_gain)| {
                preference(&candidates[a], a_gain, &candidates[b], b_gain)
            });
        let Some((i, _)) = best else {
            return;
        };
        let taken: Vec<usize> = candidates[i]
            .covers
            .iter()
            .copied()
            .filter(|k| left.contains(k))
            .collect();
        for k in &taken {
            left.remove(k);
        }
        picks.push((i, taken));
    }
}

/// Orders two candidates as picks, the better last: a family the book's stylesheets name, then
/// more clusters drawn, TrueType outlines, an upright face, a weight nearer regular, a smaller
/// font file, and last family, path and face index.
fn preference(
    a: &InstalledFace,
    a_gain: usize,
    b: &InstalledFace,
    b_gain: usize,
) -> std::cmp::Ordering {
    a.named
        .cmp(&b.named)
        .then(a_gain.cmp(&b_gain))
        .then((a.kind == Kind::TrueType).cmp(&(b.kind == Kind::TrueType)))
        .then(a.upright.cmp(&b.upright))
        .then(b.weight_gap.cmp(&a.weight_gap))
        .then(b.bytes.cmp(&a.bytes))
        .then_with(|| b.family.cmp(&a.family))
        .then_with(|| b.path.cmp(&a.path))
        .then(b.index.cmp(&a.index))
}

/// The family an embedded face is declared under, and its file name: a subset's carry `Subset`,
/// apart from the installed family's.
fn embedded_names(face: &PlannedFace) -> (String, String) {
    let stem: String = face
        .post_script_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let stem = if stem.is_empty() {
        "Font".to_string()
    } else {
        stem
    };
    if face.embedding == Embedding::Whole {
        (face.family.clone(), format!("{stem}.otf"))
    } else {
        (
            format!("{} Subset", face.family),
            format!("{stem}-Subset.ttf"),
        )
    }
}

fn face_data(
    data: &[u8],
    index: u32,
    embedding: Embedding,
    clusters: &[String],
    family: &str,
) -> Result<Vec<u8>, bokai::font::FontError> {
    if embedding == Embedding::Whole {
        return bokai::font::extract(data, index, family);
    }
    let chars: BTreeSet<char> = clusters.iter().flat_map(|c| c.chars()).collect();
    bokai::font::subset(data, index, &chars, family)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_handles_boms_and_utf16() {
        assert_eq!(decode(b"\xEF\xBB\xBFabc"), "abc");
        assert_eq!(decode(b"abc"), "abc");
        assert_eq!(decode(b"\xFF\xFEa\x00b\x00"), "ab");
        assert_eq!(decode(b"\xFE\xFF\x00a\x00b"), "ab");
    }

    #[test]
    fn locations_split_into_member_and_line() {
        let members = vec!["OEBPS/ch1.xhtml".to_string(), "OEBPS/a:b.css".to_string()];
        assert_eq!(
            locate("OEBPS/ch1.xhtml:12", &members),
            (Some("OEBPS/ch1.xhtml".into()), Some(12))
        );
        assert_eq!(
            locate("OEBPS/ch1.xhtml", &members),
            (Some("OEBPS/ch1.xhtml".into()), None)
        );
        assert_eq!(
            locate("OEBPS/a:b.css", &members),
            (Some("OEBPS/a:b.css".into()), None)
        );
        assert_eq!(locate("<toc>", &members), (None, None));
    }

    #[test]
    fn media_types_follow_the_extension() {
        assert_eq!(media_type_for("OEBPS/styles/a.css"), Some("text/css"));
        assert_eq!(media_type_for("a.XHTML"), Some("application/xhtml+xml"));
        assert_eq!(media_type_for("a.unknown"), None);
    }

    fn tiny_epub() -> Vec<u8> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let deflated = SimpleFileOptions::default();
        zip.start_file("mimetype", stored).unwrap();
        zip.write_all(b"application/epub+zip").unwrap();
        zip.start_file("META-INF/container.xml", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#).unwrap();
        zip.start_file("OEBPS/content.opf", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="id">x</dc:identifier><dc:title>T</dc:title><dc:language>en</dc:language></metadata>
  <manifest>
    <item href="ch1.xhtml" id="ch1" media-type="application/xhtml+xml"/>
    <item href="style.css" id="css" media-type="text/css"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#).unwrap();
        zip.start_file("OEBPS/ch1.xhtml", deflated).unwrap();
        zip.write_all(b"<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>c</title></head><body><p>old</p></body></html>").unwrap();
        zip.start_file("OEBPS/style.css", deflated).unwrap();
        zip.write_all(b"p { color: red }").unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn a_book_a_kindle_draws_whole_takes_no_pictures() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("book.epub");
        std::fs::write(&path, tiny_epub()).unwrap();
        assert!(kindle_pictures(&path).unwrap().is_empty());
        assert!(kindle_pictures(&tmp.path().join("missing.epub")).is_err());
    }

    #[test]
    fn a_save_rewrites_only_the_edited_member() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("book.epub");
        std::fs::write(&path, tiny_epub()).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let p = path.to_string_lossy().to_string();

        let mut s = EpubSession::from_bytes(1, p.clone(), &std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(s.members().unwrap().len(), 5);
        assert_eq!(s.read_text("OEBPS/style.css").unwrap(), "p { color: red }");
        assert!(s.write_text("OEBPS/missing.css", "x").is_err());
        s.write_text("OEBPS/ch1.xhtml", "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>c</title></head><body><p>new</p></body></html>").unwrap();
        assert_eq!(s.dirty(), vec!["OEBPS/ch1.xhtml".to_string()]);
        assert_eq!(s.save(&conn).unwrap(), vec!["OEBPS/ch1.xhtml".to_string()]);
        assert!(s.dirty().is_empty());
        assert!(s.save(&conn).unwrap().is_empty());

        let after = std::fs::read(&path).unwrap();
        assert!(
            member_text(&p, "OEBPS/ch1.xhtml")
                .unwrap()
                .contains("<p>new</p>")
        );
        assert_eq!(
            member_text(&p, "OEBPS/style.css").unwrap(),
            "p { color: red }"
        );

        let mut s = EpubSession::from_bytes(1, p.clone(), &after).unwrap();
        let id = s
            .add("OEBPS/extra.css", "text/css", b"b { x: 1 }".to_vec())
            .unwrap();
        assert_eq!(
            s.dirty(),
            vec![
                "OEBPS/content.opf".to_string(),
                "OEBPS/extra.css".to_string()
            ]
        );
        s.save(&conn).unwrap();
        let s = EpubSession::from_bytes(1, p.clone(), &std::fs::read(&path).unwrap()).unwrap();
        let m = s.members().unwrap();
        let extra = m.iter().find(|m| m.path == "OEBPS/extra.css").unwrap();
        assert_eq!(extra.id.as_deref(), Some(id.as_str()));
        assert_eq!(extra.role, "style");
        assert!(
            !s.validate()
                .unwrap()
                .iter()
                .any(|f| f.severity == "error" && f.member.as_deref() == Some("OEBPS/extra.css"))
        );
    }

    fn installed(family: &str, kind: Kind, bytes: usize, covers: &[usize]) -> InstalledFace {
        InstalledFace {
            family: family.to_string(),
            path: format!("/fonts/{family}"),
            index: 0,
            post_script_name: family.replace(' ', ""),
            kind,
            bytes,
            upright: true,
            weight_gap: 0,
            named: false,
            covers: covers.to_vec(),
        }
    }

    #[test]
    fn emoji_take_colour_faces_and_other_clusters_take_outlines() {
        let texts = ["😀", "\u{1121C}", "\u{10A44}", "👋🏽", "∮"];
        let candidates = vec![
            installed("Apple Color Emoji", Kind::Color, 1 << 27, &[0, 1, 3]),
            installed("Noto Sans Khojki", Kind::TrueType, 60_000, &[1]),
            installed("Noto Sans Kharoshthi", Kind::TrueType, 60_000, &[2]),
            installed("Symbols", Kind::TrueType, 900_000, &[0, 4]),
        ];
        let (picks, left) = resolve(&texts, &candidates);
        assert_eq!(
            picks,
            vec![(0, vec![0, 3]), (2, vec![2]), (1, vec![1]), (3, vec![4])]
        );
        assert!(left.is_empty());

        let (picks, left) = resolve(&texts, &candidates[1..]);
        assert_eq!(picks, vec![(2, vec![0, 4]), (1, vec![2]), (0, vec![1])]);
        assert_eq!(left, vec![3]);
    }

    #[test]
    fn a_named_family_comes_first_and_whole_faces_must_be_small() {
        let texts = ["\u{1D400}", "\u{1D401}", "\u{20BB7}"];
        let mut italic = installed("Glyf Math", Kind::TrueType, 2 << 20, &[0, 1]);
        italic.upright = false;
        italic.path.push_str(" Italic");
        let candidates = vec![
            installed("Big Math", Kind::Cff, 9 << 20, &[0, 1, 2]),
            installed("Small Math", Kind::Cff, 1 << 20, &[0, 1]),
            italic,
            installed("Glyf Math", Kind::TrueType, 2 << 20, &[0, 1]),
            InstalledFace {
                named: true,
                ..installed("Book Serif", Kind::TrueType, 5 << 20, &[1])
            },
        ];
        let (picks, left) = resolve(&texts, &candidates);
        assert_eq!(picks, vec![(4, vec![1]), (3, vec![0])]);
        assert_eq!(left, vec![2]);
    }

    #[test]
    fn stylesheets_name_families_in_font_family_declarations() {
        let css = "p { font-family: \"Noto Serif\", 'Hiragino Mincho ProN', serif !important }\n@font-face { font-family: Custom; src: url(a.ttf) }\nh1{font-family :X}\nfont-family-x { }";
        let names: Vec<String> = named_families(css).into_iter().collect();
        assert_eq!(
            names,
            ["custom", "hiragino mincho pron", "noto serif", "serif", "x"]
        );
    }

    #[test]
    fn subsets_are_named_as_subsets() {
        let mut face = PlannedFace {
            family: "Noto Sans Khojki".to_string(),
            path: String::new(),
            index: 0,
            embedding: Embedding::Subset,
            clusters: Vec::new(),
            post_script_name: "NotoSansKhojki-Regular".to_string(),
            id: fontdb::ID::dummy(),
        };
        assert_eq!(
            embedded_names(&face),
            (
                "Noto Sans Khojki Subset".to_string(),
                "NotoSansKhojki-Regular-Subset.ttf".to_string()
            )
        );
        face.embedding = Embedding::Whole;
        face.post_script_name.clear();
        assert_eq!(
            embedded_names(&face),
            ("Noto Sans Khojki".to_string(), "Font.otf".to_string())
        );
    }
}
