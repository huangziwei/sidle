//! # bokai
//!
//! A high-performance, format-agnostic ebook processing engine.

pub mod export;
pub mod font;
pub mod formats;
pub mod html;
pub mod image;
pub mod import;
pub mod io;
pub mod model;
pub mod style;
pub mod text;

#[path = "jxr/src/lib.rs"]
pub mod jxr;
// `jxr` names `decode`, `ImageInput` and `encode_typed` as `crate::` paths.
pub(crate) use crate::jxr::decode;
#[allow(unused_imports)]
pub(crate) use crate::jxr::{ImageInput, encode_typed};

#[cfg(feature = "validate")]
pub mod validate;

pub(crate) mod trace;
pub(crate) mod util;

// exports from model
pub use model::{
    Book, Chapter, ContentBlock, Contributor, Format, GlyphPicture, Metadata, Node, NodeId,
    Resource, Role, SectionNode, SectionTree, SemanticMap, TextRange, TocEntry,
    extract_section_tree,
};

// exports from style
pub use style::{ComputedStyle, ListStyleType, Origin, StyleId, StylePool, Stylesheet, ToCss};

// exports from html
pub use html::compile_html;

// exports from other modules
pub use export::{
    Azw3Config, Azw3Exporter, EpubExporter, Exporter, MarkdownConfig, MarkdownExporter,
};
pub use import::{ChapterId, Importer, SpineEntry};
pub use io::{ByteSource, FileSource};
