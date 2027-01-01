//! Match properties (`comment.match_properties`): the look of the selected comment, given to every comment clicked
//! after it until Esc or a click beside them, in this document or another one.

use pdfcraft_engine::{CommentProps, DocId, Edit};

use crate::{PdfCraftApp, QuickTool};

/// Match properties while it is on.
pub(crate) struct MatchLook {
    /// The comment whose look is given.
    from: (DocId, usize, usize),
    look: CommentProps,
    /// The selection as it was last looked at: only a new one takes the look.
    seen: (Option<DocId>, Vec<(usize, usize)>),
    /// The frame that first found nothing selected.
    none_since: Option<u64>,
}

fn same<T: PartialEq>(new: Option<T>, old: Option<T>) -> Option<T> {
    new.filter(|new| Some(new) != old.as_ref())
}

/// The edits that give the comment `(page, index)`, which looks like `to`, the look `from`: of what both kinds have,
/// what differs. A text box's line is its border, and its colour its text's.
fn edits(page: usize, index: usize, from: &CommentProps, to: &CommentProps) -> Vec<Edit> {
    let (from_text, to_text) = (from.font_size.is_some(), to.font_size.is_some());
    let mut edits = Vec::new();
    // The colour of the line, from a text box its border's.
    let line = if from_text { from.border_color.or(from.color) } else { from.color };
    let color = if to_text { from.color.filter(|_| from_text) } else { line };
    // A shape without a line would not show; a text box may have no border.
    let width = from.width.filter(|w| to.width.is_some() && (to_text || *w > 0.0));
    let endings = from.endings.clone().filter(|ends| from.subtype == to.subtype && to.endings.as_ref().is_some_and(|old| old.len() == ends.len()));
    let (color, width, endings) = (same(color, to.color), same(width, to.width), same(endings, to.endings.clone()));
    let opacity = same(Some(from.opacity), Some(to.opacity));
    if color.is_some() || opacity.is_some() || width.is_some() || endings.is_some() {
        edits.push(Edit::StyleAnnotation { page, index, color, opacity, width, endings });
    }
    if to_text {
        let border = if from_text { from.border_color } else { from.color };
        if border != to.border_color {
            edits.push(Edit::BorderColorAnnotation { page, index, color: border });
        }
    }
    if let Some(size) = same(from.font_size.filter(|_| to_text), to.font_size) {
        edits.push(Edit::FontSizeAnnotation { page, index, size });
    }
    if let Some(shape) = same(from.border_shape.filter(|_| to.border_shape.is_some()), to.border_shape) {
        edits.push(Edit::BorderShapeAnnotation { page, index, shape });
    }
    if from.fillable && to.fillable && from.fill != to.fill {
        edits.push(Edit::FillAnnotation { page, index, fill: from.fill });
    }
    // The whole comment's opacity (above) sets its parts' too, so each part's own comes after it.
    let part = |from: Option<f64>, to: Option<f64>| from.filter(|_| to.is_some());
    let (fill, text) = (part(from.fill_opacity, to.fill_opacity), part(from.text_opacity, to.text_opacity));
    if (fill.is_some() || text.is_some()) && (opacity.is_some() || fill != to.fill_opacity || text != to.text_opacity) {
        edits.push(Edit::PartOpacity { page, index, fill, text });
    }
    edits
}

impl PdfCraftApp {
    /// Runs `comment.match_properties`: takes the look of the selected comment, or stops giving one.
    pub(crate) fn toggle_match_look(&mut self) -> bool {
        if self.match_look.take().is_some() {
            return true;
        }
        let Some((i, id)) = self.active_ids() else { return false };
        let Some((page, index)) = self.views[i].session.comments.primary() else { return false };
        let Some(look) = self.session.get(id).and_then(|doc| doc.comment_props(page, index)) else { return false };
        self.quick_tool = QuickTool::Select;
        self.match_look = Some(MatchLook { from: (id, page, index), look, seen: (Some(id), self.views[i].session.comments.selection()), none_since: None });
        self.notify(tl!("Click the comments to give this look. Press Esc to finish."));
        true
    }

    /// One pass of Match properties: the comments selected since the last one take the look, as one undo step. A press
    /// is over first, so that a comment dragged is not changed under the pointer. Nothing selected any more (Esc, or a
    /// click beside the comments) or another tool ends it.
    pub(crate) fn match_look_pass(&mut self, ctx: &egui::Context) {
        if self.match_look.is_none() || ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        let active = self.active_ids();
        let doc = active.map(|(_, id)| id);
        let selection = active.map(|(i, _)| self.views[i].session.comments.selection()).unwrap_or_default();
        let Some(on) = self.match_look.as_mut() else { return };
        if self.quick_tool != QuickTool::Select {
            self.match_look = None;
            return;
        }
        if selection.is_empty() && on.seen.0 == doc && !on.seen.1.is_empty() {
            // The page selects what a click is on after this pass, so a click is over only in the next frame.
            let now = ctx.cumulative_frame_nr();
            if now > *on.none_since.get_or_insert(now) {
                self.match_look = None;
            } else {
                ctx.request_repaint();
            }
            return;
        }
        on.none_since = None;
        let now = (doc, selection);
        if on.seen == now {
            return;
        }
        on.seen = now.clone();
        let (from, look) = (on.from, on.look.clone());
        let Some(doc) = doc.and_then(|id| self.session.get(id)) else { return };
        if !doc.allows_annotation() {
            return;
        }
        let mut change: Vec<Edit> = now
            .1
            .iter()
            .filter(|&&(page, index)| (doc.id, page, index) != from)
            .filter_map(|&(page, index)| doc.comment_props(page, index).filter(|p| p.restylable && !p.locked).map(|p| (page, index, p)))
            .flat_map(|(page, index, p)| edits(page, index, &look, &p))
            .collect();
        match change.len() {
            0 => {}
            1 => {
                self.apply_edit(ctx, change.remove(0));
            }
            _ => {
                self.apply_edit(ctx, Edit::Batch { label: "Change comment properties".into(), edits: change });
                // A batch lets the selection go; a new look moves no comment in the list.
                if let Some((i, _)) = active {
                    self.views[i].session.comments.select_keys(&now.1);
                }
            }
        }
    }
}
