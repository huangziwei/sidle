//! OpenType faces: [`Face`] reads one face of a font file or collection, [`subset`] cuts a
//! TrueType face to the glyphs some characters reach (glyph ids kept), [`color_pictures`] draws
//! clusters from colour bitmaps as PNGs, and [`extract`] lifts one face out of a collection.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use image::imageops::FilterType;
use image::{ImageFormat, Rgba, RgbaImage};
use ttf_parser::gsub::{SingleSubstitution, SubstitutionSubtable};
use ttf_parser::{GlyphId, PlatformId, RasterGlyphImage, RasterImageFormat, Tag};

use crate::text::draws_nothing;

/// Tables a subset leaves out: variations (the subset is the default
/// instance), bitmap, colour and SVG glyphs (not cut down with the outlines),
/// and the signature the rewrite invalidates.
const DROPPED_FROM_SUBSETS: &[&[u8; 4]] = &[
    b"DSIG", b"fvar", b"gvar", b"avar", b"cvar", b"HVAR", b"VVAR", b"MVAR", b"STAT", b"sbix",
    b"CBDT", b"CBLC", b"EBDT", b"EBLC", b"EBSC", b"bdat", b"bloc", b"COLR", b"CPAL", b"SVG ",
];

/// Name ids a rewritten `name` table copies: copyright, trademark, makers, their URLs, licence.
const CARRIED_NAMES: &[u16] = &[0, 7, 8, 9, 11, 12, 13, 14];

/// Why a face could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontError {
    /// The bytes hold no face at the index given.
    Unreadable,
    /// The face lacks a table the operation needs.
    MissingTable(&'static str),
    /// None of the requested characters has a glyph with the data the operation needs.
    NothingToKeep,
    /// The face outgrows a 16-bit count or offset.
    TooLarge,
    /// A colour bitmap could not be decoded.
    Bitmap(String),
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FontError::Unreadable => f.write_str("not a font face"),
            FontError::MissingTable(table) => write!(f, "the face has no {table} table"),
            FontError::NothingToKeep => f.write_str("the face has no glyph for these characters"),
            FontError::TooLarge => f.write_str("too many glyphs or ligatures for one face"),
            FontError::Bitmap(e) => write!(f, "colour bitmap: {e}"),
        }
    }
}

impl std::error::Error for FontError {}

/// How a face describes its glyphs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outlines {
    /// Quadratic outlines (`glyf`).
    TrueType,
    /// Cubic outlines (`CFF ` or `CFF2`).
    Cff,
    /// No outlines: bitmaps only.
    None,
}

/// One face of a font file or collection.
pub struct Face<'a> {
    face: ttf_parser::Face<'a>,
}

impl<'a> Face<'a> {
    /// The face at `index` of a font file or collection.
    pub fn parse(data: &'a [u8], index: u32) -> Option<Self> {
        ttf_parser::Face::parse(data, index)
            .ok()
            .map(|face| Self { face })
    }

    /// How many faces `data` holds: one for a font file, each member of a
    /// collection, none for anything else.
    pub fn count(data: &[u8]) -> u32 {
        match ttf_parser::fonts_in_collection(data) {
            Some(n) => n,
            None => u32::from(ttf_parser::Face::parse(data, 0).is_ok()),
        }
    }

    /// Whether the face draws `c`: maps it to a glyph other than `.notdef`
    /// one character at a time. A last-resort face, which gives whole blocks
    /// one placeholder glyph through a many-to-one range map, draws nothing.
    pub fn covers(&self, c: char) -> bool {
        glyph_of(&self.face, c).is_some()
    }

    /// Whether the face maps each character of `cluster` that has a glyph of
    /// its own; joiners, variation selectors and tag characters need none. A
    /// cluster with no such character is not covered.
    pub fn covers_cluster(&self, cluster: &str) -> bool {
        let mut visible = cluster.chars().filter(|&c| !draws_nothing(c)).peekable();
        visible.peek().is_some() && visible.all(|c| self.covers(c))
    }

    /// How the face describes its glyphs. A colour face can carry placeholder
    /// outlines beside its bitmaps; [`Face::has_color_bitmaps`] tells.
    pub fn outlines(&self) -> Outlines {
        let tables = self.face.tables();
        if tables.glyf.is_some() {
            Outlines::TrueType
        } else if tables.cff.is_some() || tables.cff2.is_some() {
            Outlines::Cff
        } else {
            Outlines::None
        }
    }

    /// Whether the face draws in colour bitmaps (`sbix` or `CBDT`).
    pub fn has_color_bitmaps(&self) -> bool {
        let tables = self.face.tables();
        tables.sbix.is_some() || tables.cbdt.is_some()
    }

    /// The family name: the typographic family (name 16) where the face has
    /// one, else the family (name 1), in English where there is a choice.
    pub fn family(&self) -> Option<String> {
        let mut best: Option<(u8, String)> = None;
        for name in self.face.names() {
            let rank = match name.name_id {
                16 => 0,
                1 => 2,
                _ => continue,
            };
            let english = name.platform_id == PlatformId::Unicode || name.language_id == 0x0409;
            let rank = rank + u8::from(!english);
            let Some(text) = name.to_string().filter(|t| !t.is_empty()) else {
                continue;
            };
            if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                best = Some((rank, text));
            }
        }
        best.map(|(_, text)| text)
    }
}

/// The face at `index` of `data` cut to the glyphs `chars` reach through `cmap`, composites and
/// substitutions, as a TrueType font file named `family`: other glyphs keep their ids with empty
/// outlines, and variation, bitmap, colour and SVG tables and glyph names are left out.
pub fn subset(
    data: &[u8],
    index: u32,
    chars: &BTreeSet<char>,
    family: &str,
) -> Result<Vec<u8>, FontError> {
    let face = ttf_parser::Face::parse(data, index).map_err(|_| FontError::Unreadable)?;
    let raw = face.raw_face();
    let glyf = raw
        .table(Tag::from_bytes(b"glyf"))
        .ok_or(FontError::MissingTable("glyf"))?;
    let loca = raw
        .table(Tag::from_bytes(b"loca"))
        .ok_or(FontError::MissingTable("loca"))?;
    let head = raw
        .table(Tag::from_bytes(b"head"))
        .filter(|h| h.len() >= 54)
        .ok_or(FontError::MissingTable("head"))?;
    let glyph_count = face.number_of_glyphs();
    let long_offsets = i16::from_be_bytes([head[50], head[51]]) != 0;
    let ranges = glyph_ranges(loca, glyph_count, long_offsets, glyf.len());

    let mut mapping = BTreeMap::new();
    let mut keep = BTreeSet::from([0u16]);
    for &c in chars {
        if let Some(glyph) = glyph_of(&face, c) {
            mapping.insert(u32::from(c), glyph.0);
            keep.insert(glyph.0);
        }
    }
    if mapping.is_empty() {
        return Err(FontError::NothingToKeep);
    }
    loop {
        let reached: BTreeSet<u16> = composite_components(glyf, &ranges, &keep)
            .into_iter()
            .chain(substitutes(&face, &keep))
            .filter(|g| *g < glyph_count && !keep.contains(g))
            .collect();
        if reached.is_empty() {
            break;
        }
        keep.extend(reached);
    }

    let mut new_glyf = Vec::new();
    let mut new_loca = Vec::with_capacity((ranges.len() + 1) * 4);
    for (glyph, range) in ranges.iter().enumerate() {
        push_u32(&mut new_loca, offset32(new_glyf.len())?);
        if u16::try_from(glyph).is_ok_and(|g| keep.contains(&g)) {
            new_glyf.extend_from_slice(&glyf[range.clone()]);
            pad4(&mut new_glyf);
        }
    }
    push_u32(&mut new_loca, offset32(new_glyf.len())?);
    let mut new_head = head.to_vec();
    new_head[50..52].copy_from_slice(&1i16.to_be_bytes());

    let mut tables = vec![
        (*b"glyf", new_glyf),
        (*b"loca", new_loca),
        (*b"head", new_head),
        (*b"cmap", cmap_table(&mapping)),
        (*b"name", name_table(Some(&face), family)),
    ];
    for (tag, bytes) in face_tables(&face) {
        if DROPPED_FROM_SUBSETS.contains(&&tag) || tables.iter().any(|(t, _)| *t == tag) {
            continue;
        }
        tables.push((tag, carried(tag, bytes)));
    }
    Ok(write_sfnt(0x0001_0000, tables))
}

/// The face at `index` of `data` as a font file of its own, named `family`:
/// every table but `DSIG` kept as it is, outlines of any kind included.
pub fn extract(data: &[u8], index: u32, family: &str) -> Result<Vec<u8>, FontError> {
    let face = ttf_parser::Face::parse(data, index).map_err(|_| FontError::Unreadable)?;
    let mut tables = vec![(*b"name", name_table(Some(&face), family))];
    for (tag, bytes) in face_tables(&face) {
        if &tag == b"DSIG" || &tag == b"name" {
            continue;
        }
        let bytes = if &tag == b"OS/2" {
            installable(bytes)
        } else {
            bytes.to_vec()
        };
        tables.push((tag, bytes));
    }
    Ok(write_sfnt(sfnt_version(data, index), tables))
}

/// Colour pictures of grapheme clusters, all one height and set on one
/// baseline, as [`color_pictures`] draws them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pictures {
    /// Pixels to the em.
    pub ppem: u16,
    /// Every picture's height, in pixels.
    pub height: u32,
    /// How far below the baseline every picture's bottom edge lies, in pixels.
    pub descent: u32,
    /// One entry per cluster, in order; `None` where the face draws no colour art for it.
    pub pictures: Vec<Option<Picture>>,
}

/// One cluster's picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// A PNG of the picture's pixels, alpha not premultiplied.
    pub png: Vec<u8>,
    /// The picture's width, in pixels.
    pub width: u32,
}

/// The colour art the face at `index` of `data` draws for each of `clusters`, shaped as text (a
/// ZWJ sequence, flag or keycap as its one glyph), as pictures at `ppem` pixels to the em sharing
/// one height and baseline; an entry is `None` for a cluster with a character the face lacks.
pub fn color_pictures<S: AsRef<str>>(
    data: &[u8],
    index: u32,
    clusters: &[S],
    ppem: u16,
) -> Result<Pictures, FontError> {
    let face = ttf_parser::Face::parse(data, index).map_err(|_| FontError::Unreadable)?;
    if face.tables().sbix.is_none() && face.tables().cbdt.is_none() {
        return Err(FontError::MissingTable("sbix or CBDT"));
    }
    let shaper = rustybuzz::Face::from_slice(data, index).ok_or(FontError::Unreadable)?;
    let ppem = ppem.max(1);
    let drawings = clusters
        .iter()
        .map(|cluster| draw_cluster(&face, &shaper, cluster.as_ref(), ppem))
        .collect::<Result<Vec<_>, _>>()?;
    let top = drawings
        .iter()
        .flatten()
        .map(|d| d.top)
        .max()
        .ok_or(FontError::NothingToKeep)?;
    let bottom = drawings
        .iter()
        .flatten()
        .map(|d| d.top - d.pixels.height() as i32)
        .min()
        .unwrap_or(0)
        .min(0);
    let height = (top - bottom) as u32;
    let pictures = drawings
        .into_iter()
        .map(|drawing| drawing.map(|d| d.framed(top - d.top, height)).transpose())
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Pictures {
        ppem,
        height,
        descent: bottom.unsigned_abs(),
        pictures,
    })
}

/// A cluster drawn in premultiplied RGBA, its top row `top` pixels above the
/// baseline.
struct Drawing {
    pixels: RgbaImage,
    top: i32,
}

impl Drawing {
    /// The drawing as a picture `height` pixels tall, its top row `offset`
    /// pixels below the picture's.
    fn framed(&self, offset: i32, height: u32) -> Result<Picture, FontError> {
        let width = self.pixels.width();
        let mut pixels = RgbaImage::new(width, height);
        image::imageops::replace(&mut pixels, &self.pixels, 0, i64::from(offset));
        for p in pixels.pixels_mut() {
            let alpha = u16::from(p[3]);
            for channel in 0..3 {
                p[channel] = match alpha {
                    0 => 0,
                    _ => ((u16::from(p[channel]) * 255 + alpha / 2) / alpha).min(255) as u8,
                };
            }
        }
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
            .map_err(|e| FontError::Bitmap(e.to_string()))?;
        Ok(Picture { png, width })
    }
}

/// `cluster` shaped in the face and drawn from its colour bitmaps at `ppem`:
/// `None` when the face lacks a glyph for one of its characters or has no
/// bitmap for any of its glyphs.
fn draw_cluster(
    face: &ttf_parser::Face,
    shaper: &rustybuzz::Face,
    cluster: &str,
    ppem: u16,
) -> Result<Option<Drawing>, FontError> {
    let mut buffer = rustybuzz::UnicodeBuffer::new();
    buffer.push_str(cluster);
    buffer.guess_segment_properties();
    let shaped = rustybuzz::shape(shaper, &[], buffer);
    let scale = f64::from(ppem) / f64::from(face.units_per_em().max(1));
    let mut pen = 0.0;
    let mut pieces: Vec<(RgbaImage, i32, i32)> = Vec::new();
    for (info, position) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
        let Ok(glyph) = u16::try_from(info.glyph_id) else {
            return Ok(None);
        };
        if glyph == 0 {
            return Ok(None);
        }
        if let Some(image) = face.glyph_raster_image(GlyphId(glyph), ppem)
            && let Some(pixels) = premultiplied_rgba(&image)?
        {
            let resize = f64::from(ppem) / f64::from(image.pixels_per_em.max(1));
            let pixels = resampled(pixels, resize);
            let left = pen + f64::from(position.x_offset) * scale + f64::from(image.x) * resize;
            let bottom = f64::from(position.y_offset) * scale + f64::from(image.y) * resize;
            let top = bottom.round() as i32 + pixels.height() as i32;
            pieces.push((pixels, left.round() as i32, top));
        }
        pen += f64::from(position.x_advance) * scale;
    }
    if pieces.is_empty() {
        return Ok(None);
    }
    let advance = pen.round() as i32;
    let left = pieces.iter().map(|(_, x, _)| *x).min().unwrap_or(0).min(0);
    let right = pieces
        .iter()
        .map(|(p, x, _)| x + p.width() as i32)
        .max()
        .unwrap_or(0)
        .max(advance);
    let top = pieces.iter().map(|(_, _, t)| *t).max().unwrap_or(0);
    let bottom = pieces
        .iter()
        .map(|(p, _, t)| t - p.height() as i32)
        .min()
        .unwrap_or(0);
    let mut pixels = RgbaImage::new((right - left).max(1) as u32, (top - bottom).max(1) as u32);
    for (piece, x, t) in &pieces {
        let (x0, y0) = (i64::from(x - left), i64::from(top - t));
        for (px, py, p) in piece.enumerate_pixels() {
            let (cx, cy) = (x0 + i64::from(px), y0 + i64::from(py));
            let (Ok(cx), Ok(cy)) = (u32::try_from(cx), u32::try_from(cy)) else {
                continue;
            };
            if cx >= pixels.width() || cy >= pixels.height() {
                continue;
            }
            let under = pixels.get_pixel_mut(cx, cy);
            let cover = 255 - u16::from(p[3]);
            for channel in 0..4 {
                under[channel] = (u16::from(p[channel])
                    + (u16::from(under[channel]) * cover + 127) / 255)
                    .min(255) as u8;
            }
        }
    }
    Ok(Some(Drawing { pixels, top }))
}

/// Premultiplied `pixels` scaled by `factor`; unchanged at a factor of one.
fn resampled(pixels: RgbaImage, factor: f64) -> RgbaImage {
    if (factor - 1.0).abs() < 1e-9 {
        return pixels;
    }
    let size = |n: u32| ((f64::from(n) * factor).round() as u32).max(1);
    let mut resized = image::imageops::resize(
        &pixels,
        size(pixels.width()),
        size(pixels.height()),
        FilterType::Lanczos3,
    );
    for p in resized.pixels_mut() {
        let alpha = p[3];
        for channel in 0..3 {
            p[channel] = p[channel].min(alpha);
        }
    }
    resized
}

/// The glyph a Unicode `cmap` subtable maps `c` to, `.notdef` excepted. A
/// many-to-one range map (format 13) assigns placeholders, not glyphs of the
/// characters, and is passed over.
fn glyph_of(face: &ttf_parser::Face, c: char) -> Option<GlyphId> {
    face.tables()
        .cmap?
        .subtables
        .into_iter()
        .filter(|s| s.is_unicode())
        .filter(|s| {
            !matches!(
                s.format,
                ttf_parser::cmap::Format::ManyToOneRangeMappings(_)
            )
        })
        .find_map(|s| s.glyph_index(u32::from(c)))
        .filter(|g| g.0 != 0)
}

/// A raster glyph image as premultiplied RGBA; `None` for formats that carry
/// no colour (monochrome and greyscale strikes).
fn premultiplied_rgba(image: &RasterGlyphImage) -> Result<Option<RgbaImage>, FontError> {
    match image.format {
        RasterImageFormat::PNG => {
            let decoded = image::load_from_memory_with_format(image.data, ImageFormat::Png)
                .map_err(|e| FontError::Bitmap(e.to_string()))?;
            let mut rgba = decoded.to_rgba8();
            for p in rgba.pixels_mut() {
                let alpha = u16::from(p[3]);
                for channel in 0..3 {
                    p[channel] = ((u16::from(p[channel]) * alpha + 127) / 255) as u8;
                }
            }
            Ok(Some(rgba))
        }
        RasterImageFormat::BitmapPremulBgra32 => {
            let (width, height) = (u32::from(image.width), u32::from(image.height));
            let needed = (width * height * 4) as usize;
            if image.data.len() < needed {
                return Err(FontError::Bitmap("truncated BGRA bitmap".to_string()));
            }
            let mut rgba = RgbaImage::new(width, height);
            for (p, bgra) in rgba.pixels_mut().zip(image.data.chunks_exact(4)) {
                *p = Rgba([bgra[2], bgra[1], bgra[0], bgra[3]]);
            }
            Ok(Some(rgba))
        }
        _ => Ok(None),
    }
}

/// The byte range of each glyph's outline in `glyf`, clamped to the table.
fn glyph_ranges(loca: &[u8], glyph_count: u16, long: bool, glyf_len: usize) -> Vec<Range<usize>> {
    let offset = |i: usize| -> usize {
        let value = if long {
            loca.get(i * 4..i * 4 + 4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
        } else {
            loca.get(i * 2..i * 2 + 2)
                .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])) * 2)
        };
        value.unwrap_or(glyf_len).min(glyf_len)
    };
    (0..usize::from(glyph_count))
        .map(|g| {
            let start = offset(g);
            start..offset(g + 1).max(start)
        })
        .collect()
}

/// The components of every composite glyph in `keep`.
fn composite_components(glyf: &[u8], ranges: &[Range<usize>], keep: &BTreeSet<u16>) -> Vec<u16> {
    let mut out = Vec::new();
    for &glyph in keep {
        let Some(range) = ranges.get(usize::from(glyph)) else {
            continue;
        };
        let data = &glyf[range.clone()];
        if data.len() < 10 || i16::from_be_bytes([data[0], data[1]]) >= 0 {
            continue;
        }
        let mut at = 10;
        while let Some(record) = data.get(at..at + 4) {
            let flags = u16::from_be_bytes([record[0], record[1]]);
            out.push(u16::from_be_bytes([record[2], record[3]]));
            at += 4 + if flags & 0x0001 != 0 { 4 } else { 2 };
            at += if flags & 0x0008 != 0 {
                2
            } else if flags & 0x0040 != 0 {
                4
            } else if flags & 0x0080 != 0 {
                8
            } else {
                0
            };
            if flags & 0x0020 == 0 {
                break;
            }
        }
    }
    out
}

/// Every glyph a `GSUB` lookup can put in place of glyphs of `keep`: single, multiple, alternate
/// and reverse-chaining substitutes, each ligature whose components are all in `keep`, and the
/// substitutes of the lookups a contextual lookup names.
fn substitutes(face: &ttf_parser::Face, keep: &BTreeSet<u16>) -> Vec<u16> {
    let Some(gsub) = face.tables().gsub else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for lookup in gsub.lookups {
        for i in 0..lookup.subtables.len() {
            let Some(subtable) = lookup.subtables.get::<SubstitutionSubtable>(i) else {
                continue;
            };
            let coverage = subtable.coverage();
            for &glyph in keep {
                let Some(index) = coverage.get(GlyphId(glyph)) else {
                    continue;
                };
                match &subtable {
                    SubstitutionSubtable::Single(SingleSubstitution::Format1 { delta, .. }) => {
                        out.push(glyph.wrapping_add(*delta as u16));
                    }
                    SubstitutionSubtable::Single(SingleSubstitution::Format2 {
                        substitutes,
                        ..
                    }) => out.extend(substitutes.get(index).map(|g| g.0)),
                    SubstitutionSubtable::Multiple(multiple) => out.extend(
                        multiple
                            .sequences
                            .get(index)
                            .into_iter()
                            .flat_map(|s| s.substitutes)
                            .map(|g| g.0),
                    ),
                    SubstitutionSubtable::Alternate(alternate) => out.extend(
                        alternate
                            .alternate_sets
                            .get(index)
                            .into_iter()
                            .flat_map(|s| s.alternates)
                            .map(|g| g.0),
                    ),
                    SubstitutionSubtable::Ligature(ligature) => {
                        for lig in ligature.ligature_sets.get(index).into_iter().flatten() {
                            if lig.components.into_iter().all(|c| keep.contains(&c.0)) {
                                out.push(lig.glyph.0);
                            }
                        }
                    }
                    SubstitutionSubtable::ReverseChainSingle(reverse) => {
                        out.extend(reverse.substitutes.get(index).map(|g| g.0));
                    }
                    SubstitutionSubtable::Context(_) | SubstitutionSubtable::ChainContext(_) => {}
                }
            }
        }
    }
    out
}

/// Every table of `face` with its bytes, in directory order.
fn face_tables<'a>(face: &ttf_parser::Face<'a>) -> Vec<([u8; 4], &'a [u8])> {
    let raw = face.raw_face();
    raw.table_records
        .into_iter()
        .filter_map(|record| {
            let start = record.offset as usize;
            let end = start.checked_add(record.length as usize)?;
            Some((record.tag.to_bytes(), raw.data.get(start..end)?))
        })
        .collect()
}

/// A table carried into a subset: `OS/2` marked installable, `post` without
/// glyph names, any other as it is.
fn carried(tag: [u8; 4], bytes: &[u8]) -> Vec<u8> {
    match &tag {
        b"OS/2" => installable(bytes),
        b"post" => post_v3(Some(bytes)),
        _ => bytes.to_vec(),
    }
}

/// `OS/2` with `fsType` 0: installable embedding.
fn installable(os2: &[u8]) -> Vec<u8> {
    let mut out = os2.to_vec();
    if out.len() >= 10 {
        out[8..10].fill(0);
    }
    out
}

/// A version 3 `post` table: the source's metrics where it has them, no
/// glyph names.
fn post_v3(source: Option<&[u8]>) -> Vec<u8> {
    let mut out = vec![0u8; 32];
    if let Some(source) = source.filter(|s| s.len() >= 32) {
        out.copy_from_slice(&source[..32]);
    }
    out[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    out
}

/// The `sfnt` version of the face at `index`: `0x00010000` for TrueType
/// outlines, `OTTO` for CFF.
fn sfnt_version(data: &[u8], index: u32) -> u32 {
    let read = |at: usize| {
        data.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    let start = if data.starts_with(b"ttcf") {
        read(12 + 4 * index as usize).unwrap_or(0) as usize
    } else {
        0
    };
    read(start).unwrap_or(0x0001_0000)
}

/// A `cmap` with a format 4 subtable for the BMP and a format 12 subtable for
/// every character, each registered for the Unicode and Windows platforms.
fn cmap_table(map: &BTreeMap<u32, u16>) -> Vec<u8> {
    let bmp: Vec<(u16, u16)> = map
        .iter()
        .filter(|(c, _)| **c < 0xFFFF)
        .map(|(c, g)| (*c as u16, *g))
        .collect();
    let mut subtables = Vec::new();
    let mut records: Vec<(u16, u16, usize)> = Vec::new();
    if let Some(format4) = cmap_format4(&bmp) {
        records.extend([(0, 3, subtables.len()), (3, 1, subtables.len())]);
        subtables.push(format4);
    }
    records.extend([(0, 4, subtables.len()), (3, 10, subtables.len())]);
    subtables.push(cmap_format12(map));
    records.sort_unstable();

    let mut offsets = Vec::with_capacity(subtables.len());
    let mut at = 4 + 8 * records.len();
    for subtable in &subtables {
        offsets.push(at as u32);
        at += subtable.len();
    }
    let mut out = Vec::with_capacity(at);
    push_u16(&mut out, 0);
    push_u16(&mut out, records.len() as u16);
    for (platform, encoding, subtable) in records {
        push_u16(&mut out, platform);
        push_u16(&mut out, encoding);
        push_u32(&mut out, offsets[subtable]);
    }
    for subtable in subtables {
        out.extend_from_slice(&subtable);
    }
    out
}

/// A format 4 `cmap` subtable mapping `entries` (ascending, below U+FFFF)
/// through delta segments; `None` where the segments outgrow the format.
fn cmap_format4(entries: &[(u16, u16)]) -> Option<Vec<u8>> {
    let mut segments: Vec<(u16, u16, u16)> = Vec::new();
    for &(c, glyph) in entries {
        let delta = glyph.wrapping_sub(c);
        match segments.last_mut() {
            Some((_, end, d)) if *end + 1 == c && *d == delta => *end = c,
            _ => segments.push((c, c, delta)),
        }
    }
    segments.push((0xFFFF, 0xFFFF, 1));
    let count = segments.len();
    let length = 16 + 8 * count;
    if length > usize::from(u16::MAX) {
        return None;
    }
    let selector = (usize::BITS - 1 - count.leading_zeros()) as u16;
    let search_range = 2 * (1u16 << selector);
    let mut out = Vec::with_capacity(length);
    for v in [
        4,
        length as u16,
        0,
        2 * count as u16,
        search_range,
        selector,
        2 * count as u16 - search_range,
    ] {
        push_u16(&mut out, v);
    }
    for (_, end, _) in &segments {
        push_u16(&mut out, *end);
    }
    push_u16(&mut out, 0);
    for (start, _, _) in &segments {
        push_u16(&mut out, *start);
    }
    for (_, _, delta) in &segments {
        push_u16(&mut out, *delta);
    }
    for _ in &segments {
        push_u16(&mut out, 0);
    }
    Some(out)
}

/// A format 12 `cmap` subtable mapping every entry of `map`.
fn cmap_format12(map: &BTreeMap<u32, u16>) -> Vec<u8> {
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for (&c, &glyph) in map {
        match groups.last_mut() {
            Some((start, end, first))
                if *end + 1 == c && *first + (c - *start) == u32::from(glyph) =>
            {
                *end = c;
            }
            _ => groups.push((c, c, u32::from(glyph))),
        }
    }
    let mut out = Vec::with_capacity(16 + 12 * groups.len());
    push_u16(&mut out, 12);
    push_u16(&mut out, 0);
    push_u32(&mut out, (16 + 12 * groups.len()) as u32);
    push_u32(&mut out, 0);
    push_u32(&mut out, groups.len() as u32);
    for (start, end, glyph) in groups {
        push_u32(&mut out, start);
        push_u32(&mut out, end);
        push_u32(&mut out, glyph);
    }
    out
}

/// A `name` table naming the face `family`, Regular, with the source face's
/// English copyright, trademark, designer and licence records.
fn name_table(source: Option<&ttf_parser::Face>, family: &str) -> Vec<u8> {
    let postscript = postscript_name(family);
    let mut records: Vec<([u16; 4], Vec<u8>)> = vec![
        ([3, 1, 0x0409, 1], utf16be(family)),
        ([3, 1, 0x0409, 2], utf16be("Regular")),
        ([3, 1, 0x0409, 3], utf16be(&postscript)),
        ([3, 1, 0x0409, 4], utf16be(family)),
        ([3, 1, 0x0409, 5], utf16be("Version 1.000")),
        ([3, 1, 0x0409, 6], utf16be(&postscript)),
    ];
    if let Some(face) = source {
        for name in face.names() {
            if name.platform_id == PlatformId::Windows
                && name.encoding_id == 1
                && name.language_id == 0x0409
                && CARRIED_NAMES.contains(&name.name_id)
            {
                records.push(([3, 1, 0x0409, name.name_id], name.name.to_vec()));
            }
        }
    }
    records.sort_by_key(|(key, _)| *key);
    records.dedup_by_key(|(key, _)| *key);
    let mut strings: Vec<u8> = Vec::new();
    let mut kept = Vec::with_capacity(records.len());
    for (key, text) in records {
        let (Ok(length), Ok(offset)) = (u16::try_from(text.len()), u16::try_from(strings.len()))
        else {
            continue;
        };
        if strings.len() + text.len() > usize::from(u16::MAX) {
            continue;
        }
        kept.push((key, length, offset));
        strings.extend_from_slice(&text);
    }
    let mut out = Vec::with_capacity(6 + 12 * kept.len() + strings.len());
    push_u16(&mut out, 0);
    push_u16(&mut out, kept.len() as u16);
    push_u16(&mut out, (6 + 12 * kept.len()) as u16);
    for (key, length, offset) in kept {
        for v in key {
            push_u16(&mut out, v);
        }
        push_u16(&mut out, length);
        push_u16(&mut out, offset);
    }
    out.extend_from_slice(&strings);
    out
}

/// A PostScript name for `family`: its printable ASCII characters other than
/// the ten PostScript delimiters, at most 63 of them.
fn postscript_name(family: &str) -> String {
    let name: String = family
        .chars()
        .filter(|c| c.is_ascii_graphic() && !"[](){}<>/%".contains(*c))
        .take(63)
        .collect();
    if name.is_empty() {
        "EmbeddedFace".to_string()
    } else {
        name
    }
}

fn utf16be(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// An `sfnt` font file holding `tables`: sorted directory, each table padded
/// to four bytes, checksums and `head.checkSumAdjustment` set.
fn write_sfnt(version: u32, mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|(tag, _)| *tag);
    let count = tables.len().max(1) as u16;
    let selector = 15 - count.leading_zeros() as u16;
    let search_range = (1u16 << selector) * 16;
    let mut out = Vec::new();
    push_u32(&mut out, version);
    push_u16(&mut out, tables.len() as u16);
    push_u16(&mut out, search_range);
    push_u16(&mut out, selector);
    push_u16(
        &mut out,
        (tables.len() as u16 * 16).saturating_sub(search_range),
    );
    let mut offset = 12 + 16 * tables.len();
    let mut head_at = None;
    for (tag, data) in &mut tables {
        if tag == b"head" && data.len() >= 12 {
            data[8..12].fill(0);
            head_at = Some(offset);
        }
        out.extend_from_slice(tag);
        push_u32(&mut out, checksum(data));
        push_u32(&mut out, offset as u32);
        push_u32(&mut out, data.len() as u32);
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        out.extend_from_slice(data);
        pad4(&mut out);
    }
    if let Some(at) = head_at {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[at + 8..at + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

/// The OpenType checksum of `data`: the sum of its big-endian 32-bit words,
/// zero-padded.
fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, word| {
        let mut bytes = [0u8; 4];
        bytes[..word.len()].copy_from_slice(word);
        sum.wrapping_add(u32::from_be_bytes(bytes))
    })
}

fn offset32(n: usize) -> Result<u32, FontError> {
    u32::try_from(n).map_err(|_| FontError::TooLarge)
}

fn pad4(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const UPEM: u16 = 1000;

    fn push_i16(out: &mut Vec<u8>, v: i16) {
        out.extend_from_slice(&v.to_be_bytes());
    }

    fn head(long_loca: bool) -> Vec<u8> {
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, 0);
        push_u32(&mut out, 0x0001_0000);
        push_u32(&mut out, 0);
        push_u32(&mut out, 0x5F0F_3CF5);
        push_u16(&mut out, 0x000B);
        push_u16(&mut out, UPEM);
        out.extend_from_slice(&[0; 16]);
        for v in [0i16, -200, 1000, 800] {
            push_i16(&mut out, v);
        }
        push_u16(&mut out, 0);
        push_u16(&mut out, 8);
        push_i16(&mut out, 2);
        push_i16(&mut out, i16::from(long_loca));
        push_i16(&mut out, 0);
        out
    }

    fn hhea(glyphs: u16) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        for v in [800i16, -200, 0] {
            push_i16(&mut out, v);
        }
        push_u16(&mut out, 1000);
        for v in [0i16, 0, 1000, 1, 0, 0, 0, 0, 0, 0, 0] {
            push_i16(&mut out, v);
        }
        push_u16(&mut out, glyphs);
        out
    }

    fn hmtx(glyphs: u16) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..glyphs {
            push_u16(&mut out, 1000);
            push_i16(&mut out, 0);
        }
        out
    }

    fn maxp_v1(glyphs: u16) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, glyphs);
        for v in [4u16, 1, 4, 1, 2, 0, 0, 0, 0, 0, 0, 1, 1] {
            push_u16(&mut out, v);
        }
        out
    }

    fn os2(fs_type: u16) -> Vec<u8> {
        let mut out = vec![0u8; 96];
        out[0..2].copy_from_slice(&4u16.to_be_bytes());
        out[8..10].copy_from_slice(&fs_type.to_be_bytes());
        out
    }

    /// A one-contour rectangle outline.
    fn rectangle(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [1, x0, y0, x1, y1] {
            push_i16(&mut out, v);
        }
        push_u16(&mut out, 3);
        push_u16(&mut out, 0);
        out.extend_from_slice(&[1, 1, 1, 1]);
        for v in [x0, x1 - x0, 0, x0 - x1] {
            push_i16(&mut out, v);
        }
        for v in [y0, 0, y1 - y0, 0] {
            push_i16(&mut out, v);
        }
        out
    }

    /// A composite placing `component` at an offset.
    fn composite(component: u16) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [-1i16, 0, 0, 500, 500] {
            push_i16(&mut out, v);
        }
        push_u16(&mut out, 0x0001 | 0x0002);
        push_u16(&mut out, component);
        push_i16(&mut out, 100);
        push_i16(&mut out, 0);
        out
    }

    fn glyf_loca(glyphs: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for g in glyphs {
            push_u32(&mut loca, glyf.len() as u32);
            glyf.extend_from_slice(g);
            pad4(&mut glyf);
        }
        push_u32(&mut loca, glyf.len() as u32);
        (glyf, loca)
    }

    /// Glyphs: 0 `.notdef`, 1 `a`, 2 `b` (composite of 3), 3 a component no
    /// character maps, 4 `c`, 5 the `a c` ligature, 6 `d`.
    pub(crate) fn outline_face() -> Vec<u8> {
        let glyphs = [
            Vec::new(),
            rectangle(0, 0, 400, 500),
            composite(3),
            rectangle(0, 0, 100, 700),
            rectangle(0, 0, 300, 300),
            rectangle(0, 0, 900, 500),
            rectangle(0, 0, 450, 600),
        ];
        let (glyf, loca) = glyf_loca(&glyphs);
        let cmap = BTreeMap::from([
            ('a' as u32, 1),
            ('b' as u32, 2),
            ('c' as u32, 4),
            ('d' as u32, 6),
        ]);
        let ligatures = BTreeMap::from([(vec![1u16, 4], 5u16)]);
        let mut tables = vec![
            (*b"head", head(true)),
            (*b"hhea", hhea(7)),
            (*b"hmtx", hmtx(7)),
            (*b"maxp", maxp_v1(7)),
            (*b"cmap", cmap_table(&cmap)),
            (*b"glyf", glyf),
            (*b"loca", loca),
            (*b"name", name_table(None, "Source Sans")),
            (*b"OS/2", os2(0x0002)),
            (*b"post", post_v3(None)),
            (*b"GSUB", gsub_ligatures(&ligatures).unwrap()),
        ];
        tables.push((*b"DSIG", vec![0, 0, 0, 1, 0, 0, 0, 0]));
        write_sfnt(0x0001_0000, tables)
    }

    /// A TrueType face drawing a square for each of `chars`.
    pub(crate) fn face_covering(chars: &[char]) -> Vec<u8> {
        let cmap: BTreeMap<u32, u16> = chars
            .iter()
            .enumerate()
            .map(|(i, c)| (u32::from(*c), i as u16 + 1))
            .collect();
        squares(chars.len() as u16 + 1, cmap_table(&cmap))
    }

    /// A TrueType face of `count` glyphs, squares but `.notdef`, under `cmap`.
    fn squares(count: u16, cmap: Vec<u8>) -> Vec<u8> {
        let mut glyphs = vec![Vec::new()];
        glyphs.extend((1..count).map(|_| rectangle(0, 0, 500, 500)));
        let (glyf, loca) = glyf_loca(&glyphs);
        write_sfnt(
            0x0001_0000,
            vec![
                (*b"head", head(true)),
                (*b"hhea", hhea(count)),
                (*b"hmtx", hmtx(count)),
                (*b"maxp", maxp_v1(count)),
                (*b"cmap", cmap),
                (*b"glyf", glyf),
                (*b"loca", loca),
                (*b"name", name_table(None, "Covering")),
                (*b"post", post_v3(None)),
            ],
        )
    }

    #[test]
    fn a_last_resort_face_covers_nothing() {
        let mut map = Vec::new();
        for v in [13u16, 0] {
            push_u16(&mut map, v);
        }
        for v in [28u32, 0, 1, 0, 0x10FFFF, 1] {
            push_u32(&mut map, v);
        }
        let mut cmap = Vec::new();
        for v in [0u16, 1, 0, 4] {
            push_u16(&mut cmap, v);
        }
        push_u32(&mut cmap, 12);
        cmap.extend(map);
        let data = squares(2, cmap);
        let raw = ttf_parser::Face::parse(&data, 0).unwrap();
        assert_eq!(raw.glyph_index('a'), Some(GlyphId(1)));
        let face = Face::parse(&data, 0).unwrap();
        assert!(!face.covers('a') && !face.covers('😀'));
        assert!(!face.covers_cluster("a"));
        assert_eq!(
            subset(&data, 0, &BTreeSet::from(['a']), "Last"),
            Err(FontError::NothingToKeep)
        );
    }

    fn png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, Rgba(color));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    /// An `sbix` table with one strike at `ppem`: each glyph a PNG placed at
    /// (x, y), or nothing.
    fn sbix(ppem: u16, glyphs: &[Option<(i16, i16, Vec<u8>)>]) -> Vec<u8> {
        let mut strike = Vec::new();
        push_u16(&mut strike, ppem);
        push_u16(&mut strike, 72);
        let mut data = Vec::new();
        let header = 4 + 4 * (glyphs.len() + 1);
        for g in glyphs {
            push_u32(&mut strike, (header + data.len()) as u32);
            if let Some((x, y, png)) = g {
                push_i16(&mut data, *x);
                push_i16(&mut data, *y);
                data.extend_from_slice(b"png ");
                data.extend_from_slice(png);
            }
        }
        push_u32(&mut strike, (header + data.len()) as u32);
        strike.extend_from_slice(&data);
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, 1);
        push_u32(&mut out, 1);
        push_u32(&mut out, 12);
        out.extend_from_slice(&strike);
        out
    }

    /// Glyphs: 0 `.notdef`, 1 `A` red, 2 `B` blue and half as wide, 3 the
    /// `A ZWJ B` ligature green, 4 `C` half-transparent red, all reaching 4 px
    /// below the baseline; 5 `D` cyan and half as tall, 8 px above it.
    pub(crate) fn color_face(ppem: u16) -> Vec<u8> {
        let side = u32::from(ppem);
        let half = side / 2;
        let glyphs = vec![
            None,
            Some((0, -4, png(side, side, [255, 0, 0, 255]))),
            Some((0, -4, png(half, side, [0, 0, 255, 255]))),
            Some((0, -4, png(side, side, [0, 255, 0, 255]))),
            Some((0, -4, png(side, side, [255, 0, 0, 128]))),
            Some((0, 8, png(side, half, [0, 255, 255, 255]))),
        ];
        let cmap = BTreeMap::from([
            ('A' as u32, 1),
            ('B' as u32, 2),
            ('C' as u32, 4),
            ('D' as u32, 5),
            (0x200D, 0),
        ]);
        let ligatures = BTreeMap::from([(vec![1u16, 0, 2], 3u16)]);
        write_sfnt(
            0x0001_0000,
            vec![
                (*b"head", head(true)),
                (*b"hhea", hhea(6)),
                (*b"hmtx", hmtx(6)),
                (*b"maxp", maxp_v1(6)),
                (*b"cmap", cmap_table(&cmap)),
                (*b"name", name_table(None, "Source Emoji")),
                (*b"post", post_v3(None)),
                (*b"sbix", sbix(ppem, &glyphs)),
                (*b"GSUB", gsub_ligatures(&ligatures).unwrap()),
            ],
        )
    }

    /// A `GSUB` table whose one lookup, under `ccmp` for every script, replaces
    /// each component sequence of `ligatures` with its glyph; within a first glyph,
    /// longer sequences are tried first.
    fn gsub_ligatures(ligatures: &BTreeMap<Vec<u16>, u16>) -> Result<Vec<u8>, FontError> {
        let mut sets: BTreeMap<u16, Vec<(&[u16], u16)>> = BTreeMap::new();
        for (components, glyph) in ligatures {
            if let Some((first, rest)) = components.split_first() {
                sets.entry(*first).or_default().push((rest, *glyph));
            }
        }
        for set in sets.values_mut() {
            set.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
        }
        let offset16 = |n: usize| u16::try_from(n).map_err(|_| FontError::TooLarge);

        let mut blobs = Vec::with_capacity(sets.len());
        for set in sets.values() {
            let mut blob = Vec::new();
            push_u16(&mut blob, offset16(set.len())?);
            let mut ligature_bytes = Vec::new();
            let table_len = 2 + 2 * set.len();
            for (rest, glyph) in set {
                push_u16(&mut blob, offset16(table_len + ligature_bytes.len())?);
                push_u16(&mut ligature_bytes, *glyph);
                push_u16(&mut ligature_bytes, offset16(rest.len() + 1)?);
                for component in rest.iter() {
                    push_u16(&mut ligature_bytes, *component);
                }
            }
            blob.extend_from_slice(&ligature_bytes);
            blobs.push(blob);
        }
        let header_len = 6 + 2 * sets.len();
        let mut subtable = Vec::new();
        push_u16(&mut subtable, 1);
        push_u16(
            &mut subtable,
            offset16(header_len + blobs.iter().map(Vec::len).sum::<usize>())?,
        );
        push_u16(&mut subtable, offset16(sets.len())?);
        let mut at = header_len;
        for blob in &blobs {
            push_u16(&mut subtable, offset16(at)?);
            at += blob.len();
        }
        for blob in blobs {
            subtable.extend_from_slice(&blob);
        }
        push_u16(&mut subtable, 1);
        push_u16(&mut subtable, offset16(sets.len())?);
        for first in sets.keys() {
            push_u16(&mut subtable, *first);
        }

        let mut out = Vec::with_capacity(56 + subtable.len());
        for v in [1, 0, 10, 30, 44] {
            push_u16(&mut out, v);
        }
        push_u16(&mut out, 1);
        out.extend_from_slice(b"DFLT");
        for v in [8, 4, 0, 0, 0xFFFF, 1, 0] {
            push_u16(&mut out, v);
        }
        push_u16(&mut out, 1);
        out.extend_from_slice(b"ccmp");
        for v in [8, 0, 1, 0] {
            push_u16(&mut out, v);
        }
        for v in [1, 4, 4, 0, 1, 8] {
            push_u16(&mut out, v);
        }
        out.extend_from_slice(&subtable);
        Ok(out)
    }

    /// Two faces as one collection.
    fn collection(faces: &[Vec<u8>]) -> Vec<u8> {
        let header = 12 + 4 * faces.len();
        let mut out = Vec::new();
        out.extend_from_slice(b"ttcf");
        push_u32(&mut out, 0x0001_0000);
        push_u32(&mut out, faces.len() as u32);
        let mut at = header;
        for face in faces {
            push_u32(&mut out, at as u32);
            at += face.len();
        }
        for face in faces {
            let base = out.len() as u32;
            let mut face = face.clone();
            let count = usize::from(u16::from_be_bytes([face[4], face[5]]));
            for i in 0..count {
                let field = 12 + 16 * i + 8;
                let offset = u32::from_be_bytes(face[field..field + 4].try_into().unwrap());
                face[field..field + 4].copy_from_slice(&(offset + base).to_be_bytes());
            }
            out.extend_from_slice(&face);
        }
        out
    }

    fn table<'a>(face: &ttf_parser::Face<'a>, tag: &[u8; 4]) -> Option<&'a [u8]> {
        face.raw_face().table(Tag::from_bytes(tag))
    }

    fn shape(data: &[u8], text: &str) -> Vec<u32> {
        let face = rustybuzz::Face::from_slice(data, 0).unwrap();
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        rustybuzz::shape(&face, &[], buffer)
            .glyph_infos()
            .iter()
            .map(|info| info.glyph_id)
            .collect()
    }

    #[test]
    fn a_face_reports_coverage_outlines_and_family() {
        let data = outline_face();
        assert_eq!(Face::count(&data), 1);
        assert_eq!(Face::count(b"not a font"), 0);
        let face = Face::parse(&data, 0).unwrap();
        assert!(face.covers('a') && face.covers('d'));
        assert!(!face.covers('z'));
        assert!(face.covers_cluster("a\u{200D}b"));
        assert!(!face.covers_cluster("az"));
        assert!(!face.covers_cluster("\u{200D}"));
        assert_eq!(face.outlines(), Outlines::TrueType);
        assert!(!face.has_color_bitmaps());
        assert_eq!(face.family().as_deref(), Some("Source Sans"));

        let color = color_face(20);
        let face = Face::parse(&color, 0).unwrap();
        assert_eq!(face.outlines(), Outlines::None);
        assert!(face.has_color_bitmaps());
    }

    #[test]
    fn a_subset_keeps_what_its_characters_reach() {
        let source = outline_face();
        let data = subset(&source, 0, &BTreeSet::from(['a', 'b', 'z']), "Kept Sans").unwrap();
        let face = ttf_parser::Face::parse(&data, 0).unwrap();
        assert_eq!(face.number_of_glyphs(), 7);
        assert_eq!(face.glyph_index('a'), Some(GlyphId(1)));
        assert_eq!(face.glyph_index('b'), Some(GlyphId(2)));
        assert_eq!(face.glyph_index('c'), None);
        assert_eq!(face.glyph_index('d'), None);
        let outline = |g: u16| face.glyph_bounding_box(GlyphId(g));
        assert!(outline(1).is_some());
        assert!(
            outline(2).is_some(),
            "the composite draws through its component"
        );
        assert!(outline(3).is_some());
        assert!(outline(4).is_none() && outline(5).is_none() && outline(6).is_none());
        assert!(table(&face, b"DSIG").is_none());
        assert!(table(&face, b"GSUB").is_some());
        assert_eq!(table(&face, b"OS/2").unwrap()[8..10], [0, 0]);
        assert_eq!(table(&face, b"post").unwrap()[0..4], [0, 3, 0, 0]);
        assert_eq!(
            Face::parse(&data, 0).unwrap().family().as_deref(),
            Some("Kept Sans")
        );
    }

    #[test]
    fn a_subset_follows_ligatures_its_characters_complete() {
        let source = outline_face();
        let data = subset(&source, 0, &BTreeSet::from(['a', 'c']), "Kept Sans").unwrap();
        let face = ttf_parser::Face::parse(&data, 0).unwrap();
        assert!(face.glyph_bounding_box(GlyphId(5)).is_some());
        assert_eq!(shape(&data, "ac"), vec![5]);
        assert!(matches!(
            subset(&source, 0, &BTreeSet::from(['z']), "X"),
            Err(FontError::NothingToKeep)
        ));
    }

    #[test]
    fn extract_lifts_one_face_out_of_a_collection() {
        let data = collection(&[color_face(20), outline_face()]);
        assert_eq!(Face::count(&data), 2);
        let lifted = extract(&data, 1, "Lifted Sans").unwrap();
        let face = ttf_parser::Face::parse(&lifted, 0).unwrap();
        assert!(ttf_parser::fonts_in_collection(&lifted).is_none());
        assert_eq!(face.glyph_index('d'), Some(GlyphId(6)));
        assert!(face.glyph_bounding_box(GlyphId(6)).is_some());
        assert!(table(&face, b"DSIG").is_none());
        assert_eq!(table(&face, b"OS/2").unwrap()[8..10], [0, 0]);
        assert_eq!(
            Face::parse(&lifted, 0).unwrap().family().as_deref(),
            Some("Lifted Sans")
        );
        assert_eq!(&lifted[0..4], &[0, 1, 0, 0]);
    }

    #[test]
    fn written_faces_carry_valid_checksums() {
        let data = subset(&outline_face(), 0, &BTreeSet::from(['a']), "Kept Sans").unwrap();
        assert_eq!(checksum(&data), 0xB1B0_AFBA);
        let count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        for i in 0..count {
            let record = &data[12 + 16 * i..28 + 16 * i];
            let offset = u32::from_be_bytes(record[8..12].try_into().unwrap()) as usize;
            let length = u32::from_be_bytes(record[12..16].try_into().unwrap()) as usize;
            let mut bytes = data[offset..offset + length].to_vec();
            if &record[0..4] == b"head" {
                bytes[8..12].fill(0);
            }
            assert_eq!(
                checksum(&bytes).to_be_bytes(),
                record[4..8],
                "{:?}",
                &record[0..4]
            );
        }
    }

    fn decoded(picture: &Picture) -> RgbaImage {
        image::load_from_memory_with_format(&picture.png, ImageFormat::Png)
            .unwrap()
            .to_rgba8()
    }

    #[test]
    fn pictures_share_one_height_and_baseline() {
        let drawn = color_pictures(&color_face(20), 0, &["A", "C", "D", "z"], 20).unwrap();
        assert_eq!((drawn.ppem, drawn.height, drawn.descent), (20, 22, 4));
        assert!(drawn.pictures[3].is_none());

        let a = drawn.pictures[0].as_ref().unwrap();
        let pixels = decoded(a);
        assert_eq!((a.width, pixels.width(), pixels.height()), (20, 20, 22));
        assert_eq!(pixels.get_pixel(0, 1).0, [0, 0, 0, 0]);
        assert_eq!(pixels.get_pixel(0, 2).0, [255, 0, 0, 255]);
        assert_eq!(pixels.get_pixel(19, 21).0, [255, 0, 0, 255]);

        let c = decoded(drawn.pictures[1].as_ref().unwrap());
        assert_eq!(c.get_pixel(5, 10).0, [255, 0, 0, 128]);

        let d = decoded(drawn.pictures[2].as_ref().unwrap());
        assert_eq!(d.get_pixel(0, 9).0, [0, 255, 255, 255]);
        assert_eq!(d.get_pixel(0, 10).0, [0, 0, 0, 0]);
    }

    #[test]
    fn art_above_the_baseline_keeps_the_baseline_in_the_picture() {
        let drawn = color_pictures(&color_face(20), 0, &["D"], 20).unwrap();
        assert_eq!((drawn.height, drawn.descent), (18, 0));
        let d = decoded(drawn.pictures[0].as_ref().unwrap());
        assert_eq!(d.get_pixel(0, 9).0, [0, 255, 255, 255]);
        assert_eq!(d.get_pixel(0, 17).0, [0, 0, 0, 0]);
    }

    #[test]
    fn a_sequence_the_face_ligates_is_one_glyph() {
        let drawn = color_pictures(&color_face(20), 0, &["A\u{200D}B", "B\u{FE0F}"], 20).unwrap();
        let joined = drawn.pictures[0].as_ref().unwrap();
        assert_eq!(joined.width, 20);
        assert_eq!(decoded(joined).get_pixel(10, 10).0, [0, 255, 0, 255]);

        let presented = drawn.pictures[1].as_ref().unwrap();
        let pixels = decoded(presented);
        assert_eq!(presented.width, 20, "the advance, wider than the bitmap");
        assert_eq!(pixels.get_pixel(5, 10).0, [0, 0, 255, 255]);
        assert_eq!(pixels.get_pixel(15, 10).0, [0, 0, 0, 0]);
    }

    #[test]
    fn a_larger_strike_is_resampled() {
        let drawn = color_pictures(&color_face(40), 0, &["A"], 20).unwrap();
        assert_eq!((drawn.height, drawn.descent), (20, 2));
        let a = drawn.pictures[0].as_ref().unwrap();
        assert_eq!(a.width, 20);
        assert_eq!(decoded(a).get_pixel(10, 10).0, [255, 0, 0, 255]);
    }

    #[test]
    fn pictures_need_colour_bitmaps() {
        assert_eq!(
            color_pictures(&outline_face(), 0, &["a"], 20).err(),
            Some(FontError::MissingTable("sbix or CBDT"))
        );
        assert_eq!(
            color_pictures(&color_face(20), 0, &["z"], 20).err(),
            Some(FontError::NothingToKeep)
        );
    }

    #[test]
    fn cmap_tables_map_both_planes() {
        let map = BTreeMap::from([
            (0x41, 3u16),
            (0x42, 4),
            (0x44, 9),
            (0x1F600, 5),
            (0x1F601, 6),
            (0x10A44, 2),
        ]);
        let data = write_sfnt(
            0x0001_0000,
            vec![
                (*b"head", head(true)),
                (*b"hhea", hhea(10)),
                (*b"hmtx", hmtx(10)),
                (*b"maxp", maxp_v1(10)),
                (*b"cmap", cmap_table(&map)),
            ],
        );
        let face = ttf_parser::Face::parse(&data, 0).unwrap();
        for (c, glyph) in map {
            assert_eq!(
                face.glyph_index(char::from_u32(c).unwrap()),
                Some(GlyphId(glyph))
            );
        }
        assert_eq!(face.glyph_index('C'), None);
    }
}
