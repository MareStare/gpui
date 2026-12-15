use crate::{EntityId, window::DrawPhase};
use std::mem;

/// Holds the notifies of the draws of the windows of an app until the last
/// draw ends. Then they reach the observers that the draws added and the
/// windows that draw the entities. A window opens and draws in the draw of
/// another window, so the draws nest.
#[derive(Default)]
pub(crate) struct DrawEffects {
    /// The count of the windows that build a frame.
    windows_building_frame: usize,

    /// The count of the windows that draw.
    windows_drawing: usize,

    /// The entities notified while a window draws, in their order.
    held: Vec<EntityId>,

    /// True from the end of the draws until the end of the effect flush that
    /// follows them.
    #[cfg(debug_assertions)]
    flushing: bool,

    /// The count of the runs of draws that started. A run starts when a
    /// window draws while no other window draws.
    #[cfg(debug_assertions)]
    draw_runs: u64,

    /// The call sites of the held notifies, while a window draws itself in a
    /// loop.
    #[cfg(debug_assertions)]
    held_traces: Option<Vec<std::backtrace::Backtrace>>,
}

impl DrawEffects {
    /// True while a window builds a frame: from the layout of the frame until
    /// its focus listeners run.
    pub(crate) fn is_building_frame(&self) -> bool {
        self.windows_building_frame > 0
    }

    /// Holds the notify of `entity` while a window draws. Returns false when
    /// no window draws.
    pub(crate) fn hold_notify(&mut self, entity: EntityId) -> bool {
        if self.windows_drawing == 0 {
            return false;
        }
        self.held.push(entity);
        #[cfg(debug_assertions)]
        if let Some(traces) = &mut self.held_traces {
            traces.push(std::backtrace::Backtrace::force_capture());
        }
        true
    }

    /// Counts a window that goes from the draw phase `from` to `to`. Returns
    /// the held notifies at the end of the last draw.
    pub(crate) fn change_phase(&mut self, from: DrawPhase, to: DrawPhase) -> Vec<EntityId> {
        match (from.builds_frame(), to.builds_frame()) {
            (false, true) => self.windows_building_frame += 1,
            (true, false) => self.windows_building_frame -= 1,
            _ => {}
        }
        match (from != DrawPhase::None, to != DrawPhase::None) {
            (false, true) => {
                #[cfg(debug_assertions)]
                if self.windows_drawing == 0 {
                    self.draw_runs += 1;
                }
                self.windows_drawing += 1;
            }
            (true, false) => {
                self.windows_drawing -= 1;
                if self.windows_drawing == 0 {
                    #[cfg(debug_assertions)]
                    {
                        self.flushing = true;
                    }
                    return mem::take(&mut self.held);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Marks the end of the effect flush that follows the draws.
    #[cfg(debug_assertions)]
    pub(crate) fn end_flush(&mut self) {
        self.flushing = false;
    }
}

/// Finds a window that draws itself in a loop: each of its frames comes only
/// from the effects of its last draw, such as a notify in a prepaint of a
/// value that changes in each frame.
#[cfg(debug_assertions)]
#[derive(Default)]
pub(crate) struct SelfDraws {
    /// The run of draws that the window last drew in.
    draw_run: u64,

    /// The effects of a draw of the window marked it dirty.
    by_draw: bool,

    /// Other code marked the window dirty, such as the effects of the draw of
    /// another window.
    by_other: bool,

    /// The frames in a row that only the effects of the last draw caused.
    in_a_row: u32,
}

#[cfg(debug_assertions)]
impl SelfDraws {
    /// The frames in a row after which a window draws itself in a loop.
    const LIMIT: u32 = 120;

    /// Marks the window dirty. In the flush after a run of draws, the mark
    /// comes from the effects of a draw of the window only when the window
    /// drew in that run.
    pub(crate) fn mark_dirty(&mut self, effects: &DrawEffects) {
        if effects.flushing && self.draw_run == effects.draw_runs {
            self.by_draw = true;
        } else {
            self.by_other = true;
        }
    }

    /// Marks the window dirty from code out of the effects of a draw.
    pub(crate) fn mark_dirty_by_other(&mut self) {
        self.by_other = true;
    }

    /// Counts the frame that starts, after the window enters its draw run.
    /// Panics when the window draws itself in a loop, with the call sites of
    /// the notifies that the last draw held.
    pub(crate) fn start_frame(&mut self, effects: &mut DrawEffects) {
        self.draw_run = effects.draw_runs;
        let by_draw_only = self.by_draw && !self.by_other;
        self.by_draw = false;
        self.by_other = false;
        if !by_draw_only {
            if self.in_a_row >= Self::LIMIT {
                effects.held_traces = None;
            }
            self.in_a_row = 0;
            return;
        }
        self.in_a_row += 1;
        if self.in_a_row == Self::LIMIT {
            effects.held_traces = Some(Vec::new());
        }
        if self.in_a_row <= Self::LIMIT {
            return;
        }
        let traces = effects.held_traces.take().unwrap_or_default();
        let held = if traces.is_empty() {
            "The last draw held no notify. Look for a deferred update or an \
             observer that the draw starts."
                .to_owned()
        } else {
            let traces = traces.iter().map(|trace| format!("{trace}"));
            format!(
                "The notifies that the last draw held:\n{}",
                traces.collect::<Vec<_>>().join("\n\n")
            )
        };
        panic!(
            "a window drew itself in {} frames in a row: the effects of each \
             draw mark it dirty again. A draw writes state only when it \
             changes. {held}",
            self.in_a_row
        );
    }
}
