//! marklore: what each frame of a `list` cost and what each row it rendered
//! cost, for replaying scrolling offline under other overscan policies.
//!
//! Off until [`set_enabled`]; off, a row costs a few reads of a flag. The app
//! collects the frames with [`take`], from the thread it draws on, between
//! frames.

use crate::{App, Bounds, ListOffset, ListState, Pixels, Size, StateInner, Window, WindowId};
use std::{
    cell::{Cell, RefCell},
    mem,
    ops::Range,
    time::{Duration, Instant},
};

/// A frame drawn.
#[derive(Clone, Debug)]
pub struct TracedFrame {
    /// The window it was drawn for.
    pub window: WindowId,
    /// How often the window's display refreshes, if the platform tells.
    pub refresh: Option<Duration>,
    /// When drawing it began.
    pub start: Instant,
    /// How long drawing it took.
    pub draw: Duration,
    /// How long presenting it took, any wait for the display included. Zero
    /// if it was not presented.
    pub present: Duration,
    /// The lists it drew.
    pub lists: Vec<TracedList>,
    /// The rows laid out since the frame before it, outside the prepaint of
    /// their list: to size the list.
    pub measured: Vec<TracedRow>,
}

/// A `list` on one frame. The times include those of its rows.
#[derive(Clone, Debug)]
pub struct TracedList {
    /// Tells the list apart from the others while it lives.
    pub id: usize,
    /// How many rows it has.
    pub items: usize,
    /// Changes when the rows' content does, not when the list scrolls.
    pub content_gen: u64,
    /// Whether it is inside a row of another list, whose times include it.
    pub nested: bool,
    /// How far it is scrolled.
    pub scroll_top: Pixels,
    /// How large it is. Another width lays every row out again.
    pub viewport: Size<Pixels>,
    /// What it did with its layer.
    pub layer: ListLayerUse,
    /// The rows it shows.
    pub visible: Range<usize>,
    /// From the first to the last row its layer holds after the frame. Empty
    /// if it was drawn without one.
    pub held: Range<usize>,
    /// How many rows the layer holds: fewer than `held` spans when some lack.
    pub held_rows: usize,
    /// How many of them it held before the frame, their records carried over.
    pub kept_rows: usize,
    /// How long laying out and prepainting it took.
    pub prepaint: Duration,
    /// How long painting it took.
    pub paint: Duration,
    /// The rows rendered, in the order they were laid out, those measured
    /// ahead for their height included. A row laid out twice is here twice:
    /// the last is the one painted, and only the first tells by its nodes
    /// whether the row's layout was warm.
    pub rows: Vec<TracedRow>,
}

/// What a `list` did with its layer on a frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListLayerUse {
    /// It was drawn without one.
    #[default]
    None,
    /// Every row was painted into it afresh: it is new, or what it held no
    /// longer stood.
    Repainted,
    /// Every row was painted into it afresh only for its having added many.
    Renewed,
    /// It kept the rows it held, and the rows it lacked were added.
    Extended,
}

/// A row rendered. A list inside the row counts towards the row's times.
#[derive(Clone, Debug, Default)]
pub struct TracedRow {
    /// Which row of its list.
    pub index: usize,
    /// How tall it is.
    pub height: Pixels,
    /// Whether it was prepainted, rather than only measured.
    pub placed: bool,
    /// Whether it uses element states, which a list drops with the row when
    /// the row leaves the viewport.
    pub has_states: bool,
    /// How long rendering its element took.
    pub render: Duration,
    /// How long laying it out took.
    pub layout: Duration,
    /// How long prepainting it took.
    pub prepaint: Duration,
    /// How long painting it took.
    pub paint: Duration,
    /// Layout nodes created for it: none when its layout was still warm, but
    /// see [`TracedList::rows`].
    pub nodes_created: u64,
    /// Layout nodes it kept from before.
    pub nodes_reused: u64,
}

#[derive(Default)]
struct Recorder {
    frames: Vec<TracedFrame>,
    drawing: Option<TracedFrame>,
    /// The lists being prepainted or painted, innermost last: where each is
    /// in the frame's lists, and since when.
    open: Vec<(usize, Instant)>,
    measured: Vec<TracedRow>,
}

impl Recorder {
    fn list(&mut self) -> Option<&mut TracedList> {
        let (list, _) = *self.open.last()?;
        self.drawing.as_mut()?.lists.get_mut(list)
    }

    fn row(&mut self, index: usize) -> Option<&mut TracedRow> {
        let mut rows = self.list()?.rows.iter_mut().rev();
        rows.find(|row| row.index == index)
    }
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static RECORDER: RefCell<Recorder> = RefCell::default();
    /// The row rendered last, how long that took, and the element states
    /// used before it: a row is laid out right after it is rendered.
    static RENDERED: Cell<Option<(usize, Duration, usize)>> = const { Cell::new(None) };
}

/// Starts or stops tracing the frames drawn on this thread, dropping what was
/// not taken.
pub fn set_enabled(on: bool) {
    ON.set(on);
    RENDERED.set(None);
    RECORDER.take();
}

/// The frames drawn since the last call.
pub fn take() -> Vec<TracedFrame> {
    RECORDER.with_borrow_mut(|recorder| mem::take(&mut recorder.frames))
}

pub(crate) fn is_enabled() -> bool {
    ON.get()
}

fn record(f: impl FnOnce(&mut Recorder)) {
    if ON.get() {
        RECORDER.with_borrow_mut(f);
    }
}

pub(crate) fn begin_draw(window: &Window, cx: &App) {
    record(|recorder| {
        recorder.open.clear();
        recorder.drawing = Some(TracedFrame {
            window: window.handle.window_id(),
            refresh: window.refresh_interval(cx),
            start: Instant::now(),
            draw: Duration::ZERO,
            present: Duration::ZERO,
            lists: Vec::new(),
            measured: Vec::new(),
        });
    });
}

pub(crate) fn end_draw() {
    record(|recorder| {
        if let Some(mut frame) = recorder.drawing.take() {
            frame.draw = frame.start.elapsed();
            frame.measured = mem::take(&mut recorder.measured);
            recorder.frames.push(frame);
        }
    });
}

/// Presents with `f` the frame drawn last for `window`. One presented before
/// keeps its time.
pub(crate) fn present(window: WindowId, f: impl FnOnce()) {
    let start = ON.get().then(Instant::now);
    f();
    if let Some(start) = start {
        record(|recorder| {
            let mut frames = recorder.frames.iter_mut().rev();
            if let Some(frame) = frames.find(|frame| frame.window == window)
                && frame.present.is_zero()
            {
                frame.present = start.elapsed();
            }
        });
    }
}

/// Starts the prepaint of the `list` of `state`.
pub(crate) fn begin_list(state: &StateInner, bounds: Bounds<Pixels>) {
    record(|recorder| {
        let Some(frame) = recorder.drawing.as_mut() else {
            return;
        };
        let nested = !recorder.open.is_empty();
        recorder.open.push((frame.lists.len(), Instant::now()));
        frame.lists.push(TracedList {
            id: state.version.id(),
            items: state.items.summary().count,
            content_gen: state.content_gen,
            nested,
            scroll_top: Pixels::ZERO,
            viewport: bounds.size,
            layer: ListLayerUse::None,
            visible: 0..0,
            held: 0..0,
            held_rows: 0,
            kept_rows: 0,
            prepaint: Duration::ZERO,
            paint: Duration::ZERO,
            rows: Vec::new(),
        });
    });
}

/// Notes what the list being prepainted does with its layer.
pub(crate) fn note_layer(layer: ListLayerUse) {
    record(|recorder| {
        if let Some(list) = recorder.list() {
            list.layer = layer;
        }
    });
}

/// Notes how many of the rows its layer held the list being prepainted keeps.
pub(crate) fn note_kept(rows: usize) {
    record(|recorder| {
        if let Some(list) = recorder.list() {
            list.kept_rows = rows;
        }
    });
}

/// Notes the rows the layer of the list being painted holds after the frame,
/// or that it has none.
pub(crate) fn note_held(rows: Option<Vec<usize>>) {
    record(|recorder| {
        let Some(list) = recorder.list() else {
            return;
        };
        let rows = rows.unwrap_or_else(|| {
            list.layer = ListLayerUse::None;
            list.kept_rows = 0;
            Vec::new()
        });
        list.held_rows = rows.len();
        list.held = match (rows.first(), rows.last()) {
            (Some(first), Some(last)) => *first..*last + 1,
            _ => 0..0,
        };
    });
}

/// Ends the prepaint of the `list` of `state`, scrolled to `scroll_top`.
pub(crate) fn end_list(state: &StateInner, scroll_top: &ListOffset) {
    record(|recorder| {
        if let Some(list) = recorder.list() {
            list.scroll_top = state.scroll_top(scroll_top);
            list.visible = state.last_laid_out_range.clone();
        }
        close(recorder, |list| &mut list.prepaint);
    });
}

/// Starts painting the `list` of `state`.
pub(crate) fn begin_list_paint(state: &ListState) {
    record(|recorder| {
        let id = state.0.borrow().version.id();
        let lists = recorder.drawing.as_ref().map(|frame| &frame.lists);
        if let Some(list) = lists.and_then(|lists| lists.iter().rposition(|list| list.id == id)) {
            recorder.open.push((list, Instant::now()));
        }
    });
}

pub(crate) fn end_list_paint(state: &ListState) {
    record(|recorder| {
        let id = state.0.borrow().version.id();
        if recorder.list().is_some_and(|list| list.id == id) {
            close(recorder, |list| &mut list.paint);
        }
    });
}

fn close(recorder: &mut Recorder, time: impl FnOnce(&mut TracedList) -> &mut Duration) {
    if let Some((_, start)) = recorder.open.last().copied()
        && let Some(list) = recorder.list()
    {
        *time(list) += start.elapsed();
    }
    recorder.open.pop();
}

/// What was counted when a step of a row began.
pub(crate) struct Step {
    start: Instant,
    states: usize,
    nodes: (u64, u64),
    /// How long rendering the row took, when it is laid out.
    render: Duration,
}

/// Starts a step of a row, if frames are traced.
pub(crate) fn step(window: &Window) -> Option<Step> {
    ON.get().then(|| Step {
        states: states(window),
        nodes: nodes(window),
        render: Duration::ZERO,
        start: Instant::now(),
    })
}

fn states(window: &Window) -> usize {
    window.next_frame.accessed_element_states.len()
}

fn nodes(window: &Window) -> (u64, u64) {
    window.layout_engine.as_ref().map_or((0, 0), |engine| {
        let stats = &engine.retention.stats;
        (stats.nodes_created, stats.nodes_reused)
    })
}

/// Ends rendering the element of the row `index`.
pub(crate) fn rendered(index: usize, step: Option<Step>) {
    if let Some(step) = step {
        RENDERED.set(Some((index, step.start.elapsed(), step.states)));
    }
}

/// Starts laying out the row `index` of a `list`, which renders each right
/// before; a `uniform_list` does not, and its rows are not traced. A row of a
/// list that is itself being laid out in a row counts towards that row.
pub(crate) fn layout_step(window: &Window, index: usize) -> Option<Step> {
    let rendered = RENDERED.take();
    if !ON.get() || crate::fast::layout::is_laying_out_list_row(window) {
        return None;
    }
    let (_, render, states) = rendered.filter(|(rendered, _, _)| *rendered == index)?;
    let step = step(window)?;
    Some(Step {
        render,
        states: step.states.min(states),
        ..step
    })
}

pub(crate) fn laid_out(window: &Window, index: usize, size: Size<Pixels>, step: Option<Step>) {
    let Some(step) = step else {
        return;
    };
    let layout = step.start.elapsed();
    let (created, reused) = nodes(window);
    let row = TracedRow {
        index,
        height: size.height,
        has_states: states(window) > step.states,
        render: step.render,
        layout,
        nodes_created: created.saturating_sub(step.nodes.0),
        nodes_reused: reused.saturating_sub(step.nodes.1),
        ..TracedRow::default()
    };
    record(|recorder| match recorder.list() {
        Some(list) => list.rows.push(row),
        None => recorder.measured.push(row),
    });
}

pub(crate) fn prepainted(window: &Window, index: usize, step: Option<Step>) {
    end_step(window, index, step, |row, time| {
        row.placed = true;
        row.prepaint += time;
    });
}

pub(crate) fn painted(window: &Window, index: usize, step: Option<Step>) {
    end_step(window, index, step, |row, time| row.paint += time);
}

fn end_step(
    window: &Window,
    index: usize,
    step: Option<Step>,
    add: impl FnOnce(&mut TracedRow, Duration),
) {
    let Some(step) = step else {
        return;
    };
    let time = step.start.elapsed();
    let has_states = states(window) > step.states;
    record(|recorder| {
        if let Some(row) = recorder.row(index) {
            row.has_states |= has_states;
            add(row, time);
        }
    });
}
