//! The renderer: Markdown to a display list, drawn with CoreText and CoreGraphics.

pub mod bidi;
#[cfg_attr(target_os = "macos", path = "canvas_cg.rs")]
#[cfg_attr(not(target_os = "macos"), path = "canvas_skia.rs")]
mod canvas;
pub mod doc;
pub mod engine;
#[cfg(test)]
mod golden;
pub mod highlight;
pub mod icons;
pub mod images;
pub mod layout;
pub mod math;
pub mod media;
pub mod mermaid;
pub mod page;
pub mod raster;
pub mod remote;
pub mod scheme;
pub mod svg;
mod svg_emoji;
pub mod text;
pub mod theme;

/// The stack size of the render threads: the viewer's file reader, the highlighter, and the Mermaid and image
/// prefetch workers.
pub const STACK: usize = 64 << 20;
