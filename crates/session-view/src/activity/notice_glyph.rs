//! What a notice's glyph says, shared by the `22 pt` tile a standalone notice leads with and the
//! bare mark a tool group's row draws (`event_row::notice_mark`), so the same notice never
//! changes icon when it groups (Hex annotation `1796927034837`).

use opencode_kit::model::{Notice, NoticeKind};
use rune::Icon;

use super::tiles::{self, TileKind};

/// The one answer both renderers ask for a notice's icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeGlyph {
    /// Instruction files changed: the shield with a check.
    Instructions,
    /// A generated image's report.
    Image,
    /// A generated video's report.
    Video,
    /// A notice that only tells: a restart, a background job's report, a plain line.
    Info,
}

impl NoticeGlyph {
    pub fn of(n: &Notice) -> Self {
        match &n.kind {
            NoticeKind::Instructions { .. } => Self::Instructions,
            // The server tags a generated image's job `image_…` and a video's `video_…`, and
            // names their notices "Image generation" / "Video generation"
            // (`packages/core/src/tool/plugin/{image,video}-generate.ts`).
            NoticeKind::Job { id, description, script: None, .. } => {
                if id.starts_with("image_") || description == "Image generation" {
                    Self::Image
                } else if id.starts_with("video_") || description == "Video generation" {
                    Self::Video
                } else {
                    Self::Info
                }
            }
            _ => Self::Info,
        }
    }

    /// The tile kind whose glyph both renderers draw.
    pub fn tile(self) -> TileKind {
        match self {
            Self::Instructions => TileKind::Rule,
            Self::Image => TileKind::Image,
            Self::Video => TileKind::Video,
            Self::Info => TileKind::Info,
        }
    }

    /// At the same `14 pt` and `1 pt` stroke whether a tile frames it or a grouped row does not.
    pub fn icon(self) -> &'static Icon {
        tiles::glyph_of(self.tile())
    }
}
