//! Narrow focus invalidation for retained subtrees and scroll layers.
//!
//! Upstream [`Window::focus`] and [`Window::blur`] call [`Window::refresh`],
//! which sets `window.refreshing = true` and forces every retained view and
//! scroll layer in the window to rebuild. Most views do not depend on which
//! element is focused, or only query whether their own [`FocusHandle`] is
//! focused.
//!
//! This module records every focus read made while a dependency recording is
//! open (`is_focused`, `contains_focused`, `within_focused`, `Window::focused`,
//! `Window::context_stack`, `Window::available_actions`) as [`FocusReads`] on
//! [`RenderDependencies`]. When focus moves on a window that already has a
//! rendered frame with a previous focus, [`invalidate`] schedules a redraw
//! without setting `window.refreshing`, and only retained subtrees, spliced
//! views, and scroll layers whose recorded focus reads produce a different
//! answer are rebuilt. Reused subtrees still update `next_frame.focus`,
//! `DispatchTree`, accessibility focus, and fire `on_focus`/`on_blur`
//! listeners in the same order as upstream.

use std::{cell::RefCell, ops::Range, rc::Rc, sync::atomic::Ordering};

use gpui_util::collections::FxHashMap;

use crate::fast::dependencies::RenderDependencies;
use crate::{App, FocusHandle, FocusId, Window};

/// One read of a window's focus state recorded while a retained subtree or
/// scroll layer was built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FocusRead {
    /// [`FocusId::is_focused`] for `id`, which returned `was`.
    IsFocused(FocusId, bool),
    /// [`FocusId::contains_focused`] for `id`, which returned `was`.
    ContainsFocused(FocusId, bool),
    /// [`FocusId::within_focused`] for `id`, which returned `was`.
    WithinFocused(FocusId, bool),
    /// [`Window::focused`] (or focus-dependent dispatch queries), which saw `was`.
    Focused(Option<FocusId>),
}

#[derive(Default)]
struct FocusReadLog {
    recordings: usize,
    /// Each read, with how many times it was made: more than once for the
    /// reads of a reused subtree, read again all at once.
    reads: Vec<(FocusRead, usize)>,
}

thread_local! {
    static FOCUS_READS: RefCell<FocusReadLog> = RefCell::new(FocusReadLog::default());
}

/// Opens a recording of focus reads, returning where in the log it starts.
#[inline]
pub(crate) fn begin_focus_reads() -> usize {
    FOCUS_READS.with_borrow_mut(|log| {
        log.recordings += 1;
        log.reads.len()
    })
}

/// Where the focus read log ends.
#[inline]
pub(crate) fn focus_reads_len() -> usize {
    FOCUS_READS.with_borrow(|log| log.reads.len())
}

/// The focus reads in `range` of the log, and those read in it outside the
/// stretches in `nested`, which lie within it.
pub(crate) fn focus_reads_in<'a>(
    range: &Range<usize>,
    nested: impl Iterator<Item = &'a Range<usize>>,
) -> (FocusReads, FocusReads) {
    if range.is_empty() {
        return (FocusReads::default(), FocusReads::default());
    }
    FOCUS_READS.with_borrow(|log| {
        let all = FocusReads::of(&log.reads[range.clone()]);
        let mut own = Vec::new();
        let mut cursor = range.start;
        for nested in nested {
            if nested.start > cursor {
                own.extend_from_slice(&log.reads[cursor..nested.start]);
            }
            cursor = cursor.max(nested.end);
        }
        if range.end > cursor {
            own.extend_from_slice(&log.reads[cursor..range.end]);
        }
        (all, FocusReads::of(&own))
    })
}

/// Closes the innermost recording of focus reads, emptying the log once none
/// is open.
#[inline]
pub(crate) fn end_focus_reads() {
    FOCUS_READS.with_borrow_mut(|log| {
        log.recordings = log.recordings.saturating_sub(1);
        if log.recordings == 0 {
            log.reads.clear();
        }
    });
}

/// Tells any open recording that `reads` were read again, as when a retained
/// subtree is reused, returning the stretch of the log they took up.
#[inline]
pub(crate) fn replay_focus_reads(reads: &FocusReads) -> Range<usize> {
    FOCUS_READS.with_borrow_mut(|log| {
        let start = log.reads.len();
        if log.recordings > 0
            && let Some(reads) = &reads.0
        {
            log.reads.extend_from_slice(reads);
        }
        start..log.reads.len()
    })
}

/// The focus reads a retained subtree or scroll layer made. Empty for subtrees
/// that do not read focus, taking no heap allocation.
///
/// Each read is kept with how many times it was made, so that a splice can
/// take away those of the views it builds again without losing the same read
/// made elsewhere, as for [`crate::fast::dependencies::StateRead`].
#[derive(Clone, Default)]
pub(crate) struct FocusReads(Option<Rc<[(FocusRead, usize)]>>);

impl FocusReads {
    fn of(reads: &[(FocusRead, usize)]) -> Self {
        if reads.is_empty() {
            return FocusReads(None);
        }
        let mut unique = Vec::<(FocusRead, usize)>::with_capacity(reads.len().min(16));
        let mut indices = FxHashMap::default();
        for &(read, count) in reads {
            let index = if reads.len() <= 8 {
                unique
                    .iter()
                    .position(|&(other, _)| other == read)
                    .unwrap_or(unique.len())
            } else {
                *indices.entry(read).or_insert(unique.len())
            };
            if let Some((_, first)) = unique.get_mut(index) {
                *first = first.saturating_add(count);
            } else {
                unique.push((read, count));
            }
        }
        FocusReads(Some(unique.into()))
    }

    pub(crate) fn union(&self, other: &Self) -> Self {
        match (&self.0, &other.0) {
            (_, None) => self.clone(),
            (None, _) => other.clone(),
            (Some(a), Some(b)) => {
                let mut combined = Vec::with_capacity(a.len() + b.len());
                combined.extend_from_slice(a);
                combined.extend_from_slice(b);
                Self::of(&combined)
            }
        }
    }

    /// These reads without those in `gaps`, which were made among them.
    /// `None` if they were not all made among them.
    fn without<'a>(&self, gaps: impl Iterator<Item = &'a FocusReads>) -> Option<Self> {
        let Some(reads) = &self.0 else {
            return Some(self.clone());
        };
        let mut removed = FxHashMap::<FocusRead, usize>::default();
        for &(read, count) in gaps.filter_map(|gap| gap.0.as_deref()).flatten() {
            let total = removed.entry(read).or_default();
            *total = total.saturating_add(count);
        }
        if removed.is_empty() {
            return Some(self.clone());
        }
        let mut kept = Vec::with_capacity(reads.len());
        for &(read, count) in reads.iter() {
            // A saturated count no longer proves that all reads are gone.
            let count = match removed.get(&read) {
                Some(&removed) if count != usize::MAX => count.checked_sub(removed)?,
                _ => count,
            };
            if count != 0 {
                kept.push((read, count));
            }
        }
        Some(FocusReads((!kept.is_empty()).then(|| kept.into())))
    }
}

/// The focus reads in `dependencies` made outside the nested views whose
/// dependencies are `gaps`, for a view drawn from last frame around those
/// views while they are built again. What they read last frame would
/// otherwise have the view built on the next frame for a focus move it was
/// drawn for already. `None` if one of the reads left gives a different
/// answer now, or it cannot be told which are left.
pub(crate) fn focus_reads_outside_gaps<'a>(
    window: &Window,
    cx: &App,
    dependencies: &RenderDependencies,
    gaps: impl Iterator<Item = &'a RenderDependencies>,
) -> Option<FocusReads> {
    let kept = dependencies
        .focus_reads
        .without(gaps.map(|gap| &gap.focus_reads))?;
    let changed = kept
        .0
        .as_deref()
        .is_some_and(|reads| focus_reads_changed_slow(window, cx, reads));
    (!changed).then_some(kept)
}

#[inline]
fn note_read(read: FocusRead) {
    FOCUS_READS.with_borrow_mut(|log| {
        if log.recordings > 0 {
            log.reads.push((read, 1));
        }
    });
}

/// Whether `id` is currently focused without recording a dependency.
///
/// Used only by internal framework hooks (`set_focus_handle`, accessibility
/// focus replay) whose work is already performed when a retained subtree is
/// reused.
#[inline(always)]
pub(crate) fn is_focused_untracked(id: FocusId, window: &Window) -> bool {
    window.focus == Some(id)
}

/// [`FocusId::is_focused`] with dependency recording.
#[inline]
pub(crate) fn is_focused(id: FocusId, window: &Window) -> bool {
    let focused = window.focus == Some(id);
    note_read(FocusRead::IsFocused(id, focused));
    focused
}

/// [`FocusId::contains_focused`] with dependency recording.
#[inline]
pub(crate) fn contains_focused(id: FocusId, window: &Window, cx: &App) -> bool {
    let contains = live_focus_id(window, cx).is_some_and(|focused| id.contains(focused, window));
    note_read(FocusRead::ContainsFocused(id, contains));
    contains
}

/// [`FocusId::within_focused`] with dependency recording.
#[inline]
pub(crate) fn within_focused(id: FocusId, window: &Window, cx: &App) -> bool {
    let within = live_focus_id(window, cx).is_some_and(|focused| focused.contains(id, window));
    note_read(FocusRead::WithinFocused(id, within));
    within
}

/// [`Window::focused`] with dependency recording.
#[inline]
pub(crate) fn focused(window: &Window, cx: &App) -> Option<FocusHandle> {
    let handle = window
        .focus
        .and_then(|id| FocusHandle::for_id(id, &cx.focus_handles));
    note_read(FocusRead::Focused(handle.as_ref().map(|h| h.id)));
    handle
}

/// Notes that the current focus id was read (e.g. `context_stack`,
/// `available_actions`).
#[inline]
pub(crate) fn note_focused(window: &Window) {
    note_read(FocusRead::Focused(window.focus));
}

/// Evaluates whether a div's tracked focus handle is focused for keyboard click
/// listeners, avoiding a focus read when the element has no click or drag
/// listeners.
#[inline]
pub(crate) fn tracked_focus_for_listeners(
    handle: Option<&FocusHandle>,
    needs_focus: bool,
    window: &Window,
) -> bool {
    if !needs_focus {
        return false;
    }
    handle.is_some_and(|handle| is_focused(handle.id, window))
}

#[inline]
fn live_focus_id(window: &Window, cx: &App) -> Option<FocusId> {
    let id = window.focus?;
    let lock = cx.focus_handles.read();
    let focus = lock.handles.get(id)?;
    (focus.ref_count.load(Ordering::Relaxed) > 0).then_some(id)
}

/// Whether any focus read in `dependencies` produces a different result under
/// `window`'s current focus state than when it was recorded.
#[inline]
pub(crate) fn focus_read_changed(
    window: &Window,
    cx: &App,
    dependencies: &RenderDependencies,
) -> bool {
    let Some(reads) = dependencies.focus_reads.0.as_deref() else {
        return false;
    };
    focus_reads_changed_slow(window, cx, reads)
}

fn focus_reads_changed_slow(window: &Window, cx: &App, reads: &[(FocusRead, usize)]) -> bool {
    let current = window.focus;
    let mut live: Option<Option<FocusId>> = None;
    let mut live_current = || *live.get_or_insert_with(|| live_focus_id(window, cx));
    let mut known: Option<bool> = None;
    let mut current_known = |live_id: Option<FocusId>| {
        *known.get_or_insert_with(|| {
            live_id.is_none_or(|id| {
                window
                    .rendered_frame
                    .dispatch_tree
                    .focusable_node_id(id)
                    .is_some()
            })
        })
    };

    reads.iter().any(|&(read, _)| match read {
        FocusRead::IsFocused(id, was) => (current == Some(id)) != was,
        FocusRead::Focused(was) => live_current() != was,
        FocusRead::ContainsFocused(id, was) => {
            let live_id = live_current();
            if !current_known(live_id) {
                true
            } else {
                let now = live_id.is_some_and(|focused| {
                    window
                        .rendered_frame
                        .dispatch_tree
                        .focus_contains(id, focused)
                });
                now != was
            }
        }
        FocusRead::WithinFocused(id, was) => {
            let live_id = live_current();
            if !current_known(live_id) {
                true
            } else {
                let now = live_id.is_some_and(|focused| {
                    window
                        .rendered_frame
                        .dispatch_tree
                        .focus_contains(focused, id)
                });
                now != was
            }
        }
    })
}

/// Schedules a redraw for a focus change (`Window::focus`, `Window::blur`, or
/// a focus move requested inside a focus listener).
///
/// Falls back to a full [`Window::refresh`] when view retention is off, no
/// retained frame has been drawn yet, or the previous rendered frame had no
/// focused element (`rendered_frame.focus.is_none()`). Otherwise marks the
/// window dirty without setting `window.refreshing`, so only subtrees whose
/// recorded focus reads changed rebuild while unrelated views and scroll layers
/// are reused.
pub(crate) fn invalidate(window: &mut Window) {
    if !window.invalidator.not_drawing() {
        return;
    }
    if !window.retained_state.view_retention
        || window.rendered_frame.retained.records.is_empty()
        || window.rendered_frame.focus.is_none()
    {
        window.refresh();
        return;
    }
    window.invalidator.set_dirty(
        true,
        #[cfg(feature = "profiler")]
        || window.window_profiler.now(),
    );
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::{FocusRead, FocusReads};
    use crate::{
        AppContext, Context, Entity, FocusHandle, FocusId, IntoElement, InteractiveElement,
        ParentElement, Render, Styled, TestAppContext, Window, div, px,
    };

    #[test]
    fn reads_of_a_rebuilt_view_go_and_the_same_read_elsewhere_stays() {
        let own = FocusRead::Focused(None);
        let shared = FocusRead::IsFocused(FocusId::default(), true);
        let nested = FocusRead::ContainsFocused(FocusId::default(), true);
        let all = FocusReads::of(&[(own, 1), (shared, 1), (nested, 2), (shared, 1)]);
        let gap = FocusReads::of(&[(shared, 1), (nested, 1), (nested, 1)]);

        let kept = all.without([&gap].into_iter()).unwrap();
        assert_eq!(kept.0.as_deref(), Some(&[(own, 1), (shared, 1)][..]));

        let none = gap.without([&gap].into_iter()).unwrap();
        assert!(none.0.is_none());

        // Reads that were not made among these cannot be taken away.
        assert!(gap.without([&gap, &gap].into_iter()).is_none());
    }

    struct FocusPane {
        focus: FocusHandle,
        builds: Rc<Cell<usize>>,
        read_focus: bool,
    }

    impl Render for FocusPane {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.builds.set(self.builds.get() + 1);
            let focused = if self.read_focus {
                self.focus.is_focused(window)
            } else {
                false
            };
            div()
                .w(px(80.))
                .h(px(30.))
                .track_focus(&self.focus)
                .child(if focused { "focused" } else { "idle" })
        }
    }

    struct IdlePane {
        focus: FocusHandle,
        builds: Rc<Cell<usize>>,
    }

    impl Render for IdlePane {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.builds.set(self.builds.get() + 1);
            let focused = self.focus.is_focused(window);
            div()
                .w(px(80.))
                .h(px(30.))
                .track_focus(&self.focus)
                .child(if focused { "focused" } else { "idle" })
        }
    }

    struct ThreePanes {
        a: Entity<FocusPane>,
        b: Entity<FocusPane>,
        c: Entity<IdlePane>,
        builds: Rc<Cell<usize>>,
    }

    impl Render for ThreePanes {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.builds.set(self.builds.get() + 1);
            div()
                .flex()
                .child(self.a.clone())
                .child(self.b.clone())
                .child(self.c.clone())
        }
    }

    #[test]
    fn focus_move_rebuilds_only_affected_views_and_preserves_listeners() {
        let mut cx = TestAppContext::single();
        let root_builds = Rc::new(Cell::new(0));
        let a_builds = Rc::new(Cell::new(0));
        let b_builds = Rc::new(Cell::new(0));
        let c_builds = Rc::new(Cell::new(0));
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        let window = cx.add_window({
            let (root_builds, a_builds, b_builds, c_builds) = (
                root_builds.clone(),
                a_builds.clone(),
                b_builds.clone(),
                c_builds.clone(),
            );
            let events = events.clone();
            move |window, cx| {
                let a = cx.new(|cx| {
                    let focus = cx.focus_handle();
                    let ev_in = events.clone();
                    let ev_out = events.clone();
                    cx.on_focus(&focus, window, move |_, _, _| ev_in.borrow_mut().push("a:focus"))
                        .detach();
                    cx.on_blur(&focus, window, move |_, _, _| ev_out.borrow_mut().push("a:blur"))
                        .detach();
                    FocusPane {
                        focus,
                        builds: a_builds,
                        read_focus: true,
                    }
                });
                let b = cx.new(|cx| {
                    let focus = cx.focus_handle();
                    let ev_in = events.clone();
                    let ev_out = events.clone();
                    cx.on_focus(&focus, window, move |_, _, _| ev_in.borrow_mut().push("b:focus"))
                        .detach();
                    cx.on_blur(&focus, window, move |_, _, _| ev_out.borrow_mut().push("b:blur"))
                        .detach();
                    FocusPane {
                        focus,
                        builds: b_builds,
                        read_focus: true,
                    }
                });
                let c = cx.new(|cx| IdlePane {
                    focus: cx.focus_handle(),
                    builds: c_builds,
                });
                ThreePanes {
                    a,
                    b,
                    c,
                    builds: root_builds,
                }
            }
        });

        let (fa, fb) = window
            .read_with(&cx, |view, cx| {
                (view.a.read(cx).focus.clone(), view.b.read(cx).focus.clone())
            })
            .unwrap();

        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap()
        };

        // The platform reports the activation on the executor, and focus events are
        // only dispatched to an active window.
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        // Initial draw and focus on A (no previous focus -> full refresh).
        cx.update_window(window.into(), |_, window, cx| window.focus(&fa, cx))
            .unwrap();
        draw(&mut cx);
        assert_eq!(*events.borrow(), vec!["a:focus"]);
        events.borrow_mut().clear();

        let (r0, a0, b0, c0) = (
            root_builds.get(),
            a_builds.get(),
            b_builds.get(),
            c_builds.get(),
        );

        // Move focus A -> B: only A and B rebuild; root splices, C is untouched.
        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fb, cx);
            assert!(
                !window.refreshing,
                "moving focus between rendered handles should not trigger full-window refresh"
            );
            assert!(window.invalidator.is_dirty());
        })
        .unwrap();
        draw(&mut cx);

        assert_eq!(a_builds.get(), a0 + 1, "blurred view A must rebuild");
        assert_eq!(b_builds.get(), b0 + 1, "focused view B must rebuild");
        assert_eq!(c_builds.get(), c0, "unrelated sibling C must not rebuild");
        assert_eq!(root_builds.get(), r0, "parent root should splice without rebuilding");
        assert_eq!(*events.borrow(), vec!["a:blur", "b:focus"]);
    }

    struct FocusStylePane {
        focus: FocusHandle,
        builds: Rc<Cell<usize>>,
    }

    impl Render for FocusStylePane {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.builds.set(self.builds.get() + 1);
            div()
                .w(px(80.))
                .h(px(30.))
                .track_focus(&self.focus)
                .focus(|s| s.border_2().border_color(crate::red()))
        }
    }

    #[test]
    fn focus_style_div_rebuilds_when_focus_moves() {
        struct Wrapper {
            a: Entity<FocusStylePane>,
            b: Entity<FocusStylePane>,
            c: Entity<IdlePane>,
        }
        impl Render for Wrapper {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .child(self.a.clone())
                    .child(self.b.clone())
                    .child(self.c.clone())
            }
        }

        let mut cx = TestAppContext::single();
        let a_builds = Rc::new(Cell::new(0));
        let b_builds = Rc::new(Cell::new(0));
        let c_builds = Rc::new(Cell::new(0));
        let window = cx.add_window({
            let (a_builds, b_builds, c_builds) =
                (a_builds.clone(), b_builds.clone(), c_builds.clone());
            move |_, cx| Wrapper {
                a: cx.new(|cx| FocusStylePane {
                    focus: cx.focus_handle(),
                    builds: a_builds,
                }),
                b: cx.new(|cx| FocusStylePane {
                    focus: cx.focus_handle(),
                    builds: b_builds,
                }),
                c: cx.new(|cx| IdlePane {
                    focus: cx.focus_handle(),
                    builds: c_builds,
                }),
            }
        });
        let (fa, fb) = window
            .read_with(&cx, |view, cx| {
                (view.a.read(cx).focus.clone(), view.b.read(cx).focus.clone())
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fa, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        let (a0, b0, c0) = (a_builds.get(), b_builds.get(), c_builds.get());
        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fb, cx);
            assert!(!window.refreshing);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(a_builds.get(), a0 + 1);
        assert_eq!(b_builds.get(), b0 + 1);
        assert_eq!(c_builds.get(), c0);
    }

    #[test]
    fn track_focus_without_focus_reads_still_fires_listeners_and_reuses_view() {
        let mut cx = TestAppContext::single();
        let a_builds = Rc::new(Cell::new(0));
        let b_builds = Rc::new(Cell::new(0));
        let c_builds = Rc::new(Cell::new(0));
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));

        let window = cx.add_window({
            let (a_builds, b_builds, c_builds, events) = (
                a_builds.clone(),
                b_builds.clone(),
                c_builds.clone(),
                events.clone(),
            );
            move |window, cx| {
                let a = cx.new(|cx| {
                    let focus = cx.focus_handle();
                    let ev = events.clone();
                    cx.on_blur(&focus, window, move |_, _, _| ev.borrow_mut().push("a:blur"))
                        .detach();
                    FocusPane {
                        focus,
                        builds: a_builds,
                        read_focus: false,
                    }
                });
                let b = cx.new(|cx| {
                    let focus = cx.focus_handle();
                    let ev = events.clone();
                    cx.on_focus(&focus, window, move |_, _, _| ev.borrow_mut().push("b:focus"))
                        .detach();
                    FocusPane {
                        focus,
                        builds: b_builds,
                        read_focus: false,
                    }
                });
                let c = cx.new(|cx| IdlePane {
                    focus: cx.focus_handle(),
                    builds: c_builds,
                });
                ThreePanes {
                    a,
                    b,
                    c,
                    builds: Rc::new(Cell::new(0)),
                }
            }
        });
        let (fa, fb) = window
            .read_with(&cx, |view, cx| {
                (view.a.read(cx).focus.clone(), view.b.read(cx).focus.clone())
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fa, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        events.borrow_mut().clear();
        let (a0, b0) = (a_builds.get(), b_builds.get());
        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fb, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert_eq!(a_builds.get(), a0, "pure track_focus view A can stay reused");
        assert_eq!(b_builds.get(), b0, "pure track_focus view B can stay reused");
        assert_eq!(*events.borrow(), vec!["a:blur", "b:focus"]);
    }

    #[test]
    fn contains_focused_and_key_context_update_under_narrow_focus_invalidation() {
        struct Child {
            focus: FocusHandle,
        }
        impl Render for Child {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(40.)).h(px(20.)).track_focus(&self.focus)
            }
        }
        struct Container {
            focus: FocusHandle,
            child: Entity<Child>,
            builds: Rc<Cell<usize>>,
            saw_contains: Rc<Cell<bool>>,
            context_name: &'static str,
        }
        impl Render for Container {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.builds.set(self.builds.get() + 1);
                self.saw_contains.set(self.focus.contains_focused(window, cx));
                div()
                    .w(px(80.))
                    .h(px(30.))
                    .key_context(self.context_name)
                    .track_focus(&self.focus)
                    .child(self.child.clone())
            }
        }
        struct Root {
            left: Entity<Container>,
            right: Entity<Container>,
            idle: Entity<IdlePane>,
        }
        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .child(self.left.clone())
                    .child(self.right.clone())
                    .child(self.idle.clone())
            }
        }

        let mut cx = TestAppContext::single();
        let (lb, rb, ib) = (
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(0)),
        );
        let (lc, rc) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let window = cx.add_window({
            let (lb, rb, ib, lc, rc) = (lb.clone(), rb.clone(), ib.clone(), lc.clone(), rc.clone());
            move |_, cx| {
                let left_child = cx.new(|cx| Child { focus: cx.focus_handle() });
                let right_child = cx.new(|cx| Child { focus: cx.focus_handle() });
                Root {
                    left: cx.new(|cx| Container {
                        focus: cx.focus_handle(),
                        child: left_child,
                        builds: lb,
                        saw_contains: lc,
                        context_name: "LeftPane",
                    }),
                    right: cx.new(|cx| Container {
                        focus: cx.focus_handle(),
                        child: right_child,
                        builds: rb,
                        saw_contains: rc,
                        context_name: "RightPane",
                    }),
                    idle: cx.new(|cx| IdlePane {
                        focus: cx.focus_handle(),
                        builds: ib,
                    }),
                }
            }
        });
        let (fl, fr) = window
            .read_with(&cx, |root, cx| {
                (
                    root.left.read(cx).child.read(cx).focus.clone(),
                    root.right.read(cx).child.read(cx).focus.clone(),
                )
            })
            .unwrap();

        cx.update_window(window.into(), |_, window, cx| {
            window.activate_window();
            window.focus(&fl, cx);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(lc.get());
        assert!(!rc.get());
        let (l0, r0, i0) = (lb.get(), rb.get(), ib.get());

        cx.update_window(window.into(), |_, window, cx| {
            window.focus(&fr, cx);
            assert!(!window.refreshing);
            window.draw(cx).clear(cx);
            let contexts: Vec<String> = window
                .context_stack()
                .into_iter()
                .flat_map(|ctx| ctx.primary().map(|s| s.key.to_string()))
                .collect();
            assert!(contexts.iter().any(|c| c == "RightPane"));
            assert!(!contexts.iter().any(|c| c == "LeftPane"));
        })
        .unwrap();
        assert!(!lc.get());
        assert!(rc.get());
        assert_eq!(lb.get(), l0 + 1);
        assert_eq!(rb.get(), r0 + 1);
        assert_eq!(ib.get(), i0);

        // Blur clears focus without rebuilding idle sibling.
        let (l1, r1, i1) = (lb.get(), rb.get(), ib.get());
        cx.update_window(window.into(), |_, window, cx| {
            window.blur(cx);
            assert!(!window.refreshing);
            window.draw(cx).clear(cx);
        })
        .unwrap();
        assert!(!lc.get());
        assert!(!rc.get());
        assert_eq!(lb.get(), l1);
        assert_eq!(rb.get(), r1 + 1);
        assert_eq!(ib.get(), i1);
    }
}
