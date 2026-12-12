//! Where a prompt lands: the keys the timeline mounts once the server delivers a prompt, and
//! the row the open tray's room hands off to.
//!
//! A queued prompt's strip row is keyed `queued-{origin}` (its prompt's id as first queued), while
//! the timeline mounts `u-{id}` for words or comments and `ui-{id}` for files alone. Neither can
//! be synthesized from the delivery's inbox id: an edit can leave `queued-A` drawn for a prompt
//! the wire calls B, and a files-only prompt never draws a bubble. Both are read from the same
//! facts the projection uses (`delivery::rows`, `prompt_images_in`) before the inbox drops the
//! item, so an automatic delivery flies from the row that is actually there into the row that
//! actually mounts.

use opencode_kit::model;

use super::view::{Row, row_label};

/// The timeline keys one prompt mounts when delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEnds {
    /// The delivered prompt's id (the transcript message's).
    pub id: String,
    /// The row the tray's room hands off to (`delivery::rows`).
    pub row: String,
    /// The face a launch lands on: `u-{id}/bubble` or `ui-{id}/attachments`.
    pub face: String,
}

impl Row {
    /// The keys the timeline mounts for this prompt once it is delivered: its bubble, or the
    /// files it carries alone. None when it draws neither (`delivery::rows`,
    /// `prompt_images_in`).
    pub fn timeline_ends(&self) -> Option<TimelineEnds> {
        if !self.text.is_empty() || !model::user_comments(&self.id).is_empty() {
            return Some(TimelineEnds { id: self.id.clone(), row: format!("u-{}", self.id), face: format!("u-{}/bubble", self.id) });
        }
        if self.files > 0 || !model::user_secrets(&self.id).is_empty() {
            return Some(TimelineEnds { id: self.id.clone(), row: format!("ui-{}", self.id), face: format!("ui-{}/attachments", self.id) });
        }
        None
    }
}

/// The timeline keys `item` mounts once delivered, decided from its own words, comments, files
/// and secrets while the inbox still holds it.
pub fn delivered_ends(item: &model::InboxItem) -> Option<TimelineEnds> {
    row_label(item).into_row(item.id.clone(), false).timeline_ends()
}
