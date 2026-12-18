//! Panes: one window split into several views, each showing a tab, like tmux splits a terminal.
//!
//! The layout is a binary tree. A split puts two subtrees side by side or one above the other;
//! a leaf is a pane. A tab is shown in at most one pane at a time, and the focused pane is the
//! one the address bar, the navigation buttons and the tab strip speak for.
//!
//! The focused pane can be zoomed to fill the window, the others hidden behind it until the
//! zoom is undone. As in tmux, anything that changes the layout or moves the focus undoes it.
//!
//! This is the model only; the frontend builds its widgets from [`PaneLayout::root`].

use crate::tab::TabId;
use std::collections::HashMap;

/// A split, named by the first pane on each side of it. The name holds while panes inside it
/// split, and while panes close that are not first on either side.
pub type SplitKey = (PaneId, PaneId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaneId(u32);

/// How a split arranges its two halves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    /// Side by side, a vertical divider between them.
    Horizontal,
    /// One above the other.
    Vertical,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneNode {
    Leaf(PaneId),
    Split {
        split: Split,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
}

impl PaneNode {
    /// The name of this split; `None` for a pane.
    pub fn key(&self) -> Option<SplitKey> {
        match self {
            PaneNode::Leaf(_) => None,
            PaneNode::Split { first, second, .. } => Some((first.first_leaf(), second.first_leaf())),
        }
    }

    fn first_leaf(&self) -> PaneId {
        match self {
            PaneNode::Leaf(id) => *id,
            PaneNode::Split { first, .. } => first.first_leaf(),
        }
    }

    fn has_split(&self, key: SplitKey) -> bool {
        match self {
            PaneNode::Leaf(_) => false,
            PaneNode::Split { first, second, .. } => self.key() == Some(key) || first.has_split(key) || second.has_split(key),
        }
    }

    fn contains(&self, pane: PaneId) -> bool {
        match self {
            PaneNode::Leaf(id) => *id == pane,
            PaneNode::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
        }
    }

    fn leaves(&self, out: &mut Vec<PaneId>) {
        match self {
            PaneNode::Leaf(id) => out.push(*id),
            PaneNode::Split { first, second, .. } => {
                first.leaves(out);
                second.leaves(out);
            }
        }
    }

    /// Replace the leaf `pane` with a split of it and `new`.
    fn split_leaf(&mut self, pane: PaneId, split: Split, new: PaneId) -> bool {
        match self {
            PaneNode::Leaf(id) if *id == pane => {
                *self = PaneNode::Split {
                    split,
                    first: Box::new(PaneNode::Leaf(pane)),
                    second: Box::new(PaneNode::Leaf(new)),
                };
                true
            }
            PaneNode::Leaf(_) => false,
            PaneNode::Split { first, second, .. } => first.split_leaf(pane, split, new) || second.split_leaf(pane, split, new),
        }
    }

    /// Remove the leaf `pane`; its sibling takes the place of their split. Returns the first
    /// leaf of that sibling, which is where focus goes.
    fn remove_leaf(&mut self, pane: PaneId) -> Option<PaneId> {
        let PaneNode::Split { first, second, .. } = self else {
            return None;
        };
        let survivor = if **first == PaneNode::Leaf(pane) {
            Some(std::mem::replace(&mut **second, PaneNode::Leaf(pane)))
        } else if **second == PaneNode::Leaf(pane) {
            Some(std::mem::replace(&mut **first, PaneNode::Leaf(pane)))
        } else {
            None
        };
        match survivor {
            Some(node) => {
                *self = node;
                let mut leaves = Vec::new();
                self.leaves(&mut leaves);
                leaves.first().copied()
            }
            None if first.contains(pane) => first.remove_leaf(pane),
            None => second.remove_leaf(pane),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PaneLayout {
    root: PaneNode,
    focused: PaneId,
    tabs: HashMap<PaneId, TabId>,
    next_id: u32,
    /// The focused pane fills the window.
    zoomed: bool,
    /// Where each split's divider sits, as a part of the split's size; halves when unset.
    ratios: HashMap<SplitKey, f64>,
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl PaneLayout {
    /// One pane, showing nothing yet.
    pub fn new() -> Self {
        let first = PaneId(0);
        Self {
            root: PaneNode::Leaf(first),
            focused: first,
            tabs: HashMap::new(),
            next_id: 1,
            zoomed: false,
            ratios: HashMap::new(),
        }
    }

    pub fn root(&self) -> &PaneNode {
        &self.root
    }

    /// Whether the window shows more than one pane.
    pub fn is_split(&self) -> bool {
        matches!(self.root, PaneNode::Split { .. })
    }

    /// Whether the focused pane is zoomed to fill the window.
    pub fn is_zoomed(&self) -> bool {
        self.zoomed
    }

    /// Zoom the focused pane, or undo the zoom. A window of one pane has nothing to zoom.
    pub fn toggle_zoom(&mut self) {
        self.zoomed = !self.zoomed && self.is_split();
    }

    /// Every pane, left to right and top to bottom.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.root.leaves(&mut out);
        out
    }

    pub fn focused(&self) -> PaneId {
        self.focused
    }

    /// Focus `pane`. Ignored for a pane that is not in the layout.
    /// Moving the focus elsewhere undoes a zoom.
    pub fn focus(&mut self, pane: PaneId) {
        if self.root.contains(pane) && pane != self.focused {
            self.focused = pane;
            self.zoomed = false;
        }
    }

    /// The pane after (`+1`) or before (`-1`) the focused one, wrapping around.
    pub fn neighbour(&self, step: i32) -> PaneId {
        let panes = self.panes();
        let at = panes.iter().position(|p| *p == self.focused).unwrap_or(0) as i64;
        let len = panes.len() as i64;
        panes[(at + i64::from(step)).rem_euclid(len) as usize]
    }

    /// Split `pane` in two; the new, empty pane comes after it and takes focus.
    pub fn split(&mut self, pane: PaneId, split: Split) -> Option<PaneId> {
        let new = PaneId(self.next_id);
        if !self.root.split_leaf(pane, split, new) {
            return None;
        }
        self.next_id += 1;
        self.focused = new;
        self.zoomed = false;
        Some(new)
    }

    /// Split `pane` and show `tab` in the new half, which takes the focus.
    pub fn split_to_show(&mut self, pane: PaneId, split: Split, tab: TabId) -> Option<PaneId> {
        let new = self.split(pane, split)?;
        self.show(new, tab);
        Some(new)
    }

    /// Close `pane`. Returns the tab it showed, which the frontend parks rather than closes.
    /// The last pane cannot be closed.
    pub fn close(&mut self, pane: PaneId) -> Option<TabId> {
        if !self.is_split() || !self.root.contains(pane) {
            return None;
        }
        let next = self.root.remove_leaf(pane);
        self.zoomed = false;
        let root = &self.root;
        self.ratios.retain(|key, _| root.has_split(*key));
        if self.focused == pane {
            if let Some(next) = next {
                self.focused = next;
            }
        }
        self.tabs.remove(&pane)
    }

    pub fn tab_in(&self, pane: PaneId) -> Option<TabId> {
        self.tabs.get(&pane).copied()
    }

    pub fn pane_of(&self, tab: TabId) -> Option<PaneId> {
        self.tabs.iter().find(|(_, t)| **t == tab).map(|(p, _)| *p)
    }

    /// Show `tab` in `pane`. A tab is shown in one pane at most, so it leaves the pane it was
    /// in, which is left empty. Returns the tab `pane` showed before, now hidden.
    pub fn show(&mut self, pane: PaneId, tab: TabId) -> Option<TabId> {
        if !self.root.contains(pane) {
            return None;
        }
        if let Some(previous) = self.pane_of(tab) {
            self.tabs.remove(&previous);
        }
        self.tabs.insert(pane, tab).filter(|old| *old != tab)
    }

    /// `tab` closed: the pane that showed it shows nothing now. Returns that pane.
    pub fn forget_tab(&mut self, tab: TabId) -> Option<PaneId> {
        let pane = self.pane_of(tab)?;
        self.tabs.remove(&pane);
        Some(pane)
    }

    /// Where the divider of the split `key` sits, as a part of the split's size.
    pub fn ratio(&self, key: SplitKey) -> f64 {
        self.ratios.get(&key).copied().unwrap_or(0.5)
    }

    /// The divider of the split `key` was moved to `ratio` of its size. Ignored for a split
    /// that is not in the layout and for a ratio outside 0..=1.
    pub fn set_ratio(&mut self, key: SplitKey, ratio: f64) {
        if (0.0..=1.0).contains(&ratio) && self.root.has_split(key) {
            self.ratios.insert(key, ratio);
        }
    }

    /// Every pane on screen: all of them, or the zoomed one.
    pub fn visible_panes(&self) -> Vec<PaneId> {
        if self.zoomed {
            vec![self.focused]
        } else {
            self.panes()
        }
    }

    /// Every tab on screen.
    pub fn visible_tabs(&self) -> Vec<TabId> {
        self.visible_panes().into_iter().filter_map(|p| self.tab_in(p)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_layout_is_one_focused_pane() {
        let layout = PaneLayout::new();
        assert!(!layout.is_split());
        assert_eq!(layout.panes(), vec![layout.focused()]);
    }

    #[test]
    fn a_split_adds_a_pane_after_the_one_split_and_focuses_it() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        assert!(layout.is_split());
        assert_eq!(layout.panes(), vec![first, second]);
        assert_eq!(layout.focused(), second);

        // Splitting the first pane again nests the split inside it, before the second.
        let third = layout.split(first, Split::Vertical).unwrap();
        assert_eq!(layout.panes(), vec![first, third, second]);
        assert_eq!(
            layout.root(),
            &PaneNode::Split {
                split: Split::Horizontal,
                first: Box::new(PaneNode::Split {
                    split: Split::Vertical,
                    first: Box::new(PaneNode::Leaf(first)),
                    second: Box::new(PaneNode::Leaf(third)),
                }),
                second: Box::new(PaneNode::Leaf(second)),
            }
        );
    }

    #[test]
    fn splitting_a_pane_that_is_not_there_does_nothing() {
        let mut layout = PaneLayout::new();
        assert_eq!(layout.split(PaneId(42), Split::Horizontal), None);
        assert!(!layout.is_split());
    }

    #[test]
    fn closing_a_pane_gives_its_place_and_focus_to_its_sibling() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let third = layout.split(second, Split::Vertical).unwrap();
        let tab = TabId::new();
        layout.show(third, tab);

        assert_eq!(layout.close(third), Some(tab));
        assert_eq!(layout.panes(), vec![first, second]);
        assert_eq!(layout.focused(), second);
        assert_eq!(layout.pane_of(tab), None);

        // A sibling that is itself split moves up whole.
        let fourth = layout.split(second, Split::Vertical).unwrap();
        layout.focus(first);
        layout.close(first);
        assert_eq!(
            layout.root(),
            &PaneNode::Split {
                split: Split::Vertical,
                first: Box::new(PaneNode::Leaf(second)),
                second: Box::new(PaneNode::Leaf(fourth)),
            }
        );
        assert_eq!(layout.focused(), second);
    }

    #[test]
    fn closing_an_unfocused_pane_keeps_the_focus() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        layout.split(second, Split::Horizontal).unwrap();
        layout.focus(first);
        layout.close(second);
        assert_eq!(layout.focused(), first);
    }

    #[test]
    fn the_last_pane_cannot_be_closed() {
        let mut layout = PaneLayout::new();
        let only = layout.focused();
        let tab = TabId::new();
        layout.show(only, tab);
        assert_eq!(layout.close(only), None);
        assert_eq!(layout.tab_in(only), Some(tab));
    }

    #[test]
    fn a_tab_is_shown_in_one_pane_at_most() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let (a, b) = (TabId::new(), TabId::new());

        assert_eq!(layout.show(first, a), None);
        assert_eq!(layout.show(second, b), None);
        // Showing `a` on the right moves it there, hiding `b` and leaving the left pane empty.
        assert_eq!(layout.show(second, a), Some(b));
        assert_eq!(layout.tab_in(first), None);
        assert_eq!(layout.pane_of(a), Some(second));
        assert_eq!(layout.visible_tabs(), vec![a]);
        // Showing a tab where it already is hides nothing.
        assert_eq!(layout.show(second, a), None);
    }

    #[test]
    fn a_closed_tab_leaves_its_pane_empty() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let tab = TabId::new();
        layout.show(first, tab);
        assert_eq!(layout.forget_tab(tab), Some(first));
        assert_eq!(layout.tab_in(first), None);
        assert_eq!(layout.forget_tab(tab), None);
    }

    #[test]
    fn a_zoomed_pane_is_the_only_one_on_screen() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let (a, b) = (TabId::new(), TabId::new());
        layout.show(first, a);
        layout.show(second, b);

        layout.toggle_zoom();
        assert!(layout.is_zoomed());
        assert_eq!(layout.visible_panes(), vec![second]);
        assert_eq!(layout.visible_tabs(), vec![b]);
        // The layout itself is kept, to come back to.
        assert_eq!(layout.panes(), vec![first, second]);

        layout.toggle_zoom();
        assert!(!layout.is_zoomed());
        assert_eq!(layout.visible_tabs(), vec![a, b]);
    }

    #[test]
    fn one_pane_cannot_be_zoomed() {
        let mut layout = PaneLayout::new();
        layout.toggle_zoom();
        assert!(!layout.is_zoomed());
    }

    #[test]
    fn splitting_closing_or_moving_the_focus_undoes_a_zoom() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();

        layout.toggle_zoom();
        layout.focus(second);
        assert!(layout.is_zoomed(), "focusing the zoomed pane itself keeps the zoom");
        layout.focus(first);
        assert!(!layout.is_zoomed());

        layout.toggle_zoom();
        let third = layout.split(first, Split::Vertical).unwrap();
        assert!(!layout.is_zoomed());

        layout.toggle_zoom();
        layout.close(third);
        assert!(!layout.is_zoomed());
    }

    #[test]
    fn focus_moves_around_the_panes_in_order() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let third = layout.split(second, Split::Vertical).unwrap();
        assert_eq!(layout.neighbour(1), first);
        assert_eq!(layout.neighbour(-1), second);
        layout.focus(first);
        assert_eq!(layout.neighbour(-1), third);
        // A pane that is gone cannot be focused.
        layout.close(third);
        layout.focus(third);
        assert_eq!(layout.focused(), first);
    }

    #[test]
    fn a_split_to_show_a_tab_leaves_no_pane_empty() {
        let mut layout = PaneLayout::new();
        let (a, b, c) = (TabId::new(), TabId::new(), TabId::new());
        let first = layout.focused();
        layout.show(first, a);
        let second = layout.split_to_show(first, Split::Horizontal, b).unwrap();
        assert_eq!(layout.focused(), second);
        assert_eq!(layout.tab_in(second), Some(b));

        // Focus moving back before anything else happens changes nothing about the new pane.
        layout.focus(first);
        let third = layout.split_to_show(second, Split::Vertical, c).unwrap();
        assert_eq!(layout.focused(), third);
        for (pane, tab) in [(first, a), (second, b), (third, c)] {
            assert_eq!(layout.tab_in(pane), Some(tab));
        }

        // Closing a pane focuses a sibling that shows a tab.
        layout.close(third);
        assert_eq!(layout.tab_in(layout.focused()), Some(b));
    }

    #[test]
    fn a_divider_keeps_its_place_while_the_layout_changes_around_it() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let outer = layout.root().key().unwrap();
        assert_eq!(layout.ratio(outer), 0.5);
        layout.set_ratio(outer, 0.3);

        // Focus, zoom and splits on either side leave it where it was.
        layout.focus(first);
        layout.toggle_zoom();
        layout.toggle_zoom();
        let third = layout.split(first, Split::Vertical).unwrap();
        let fourth = layout.split(second, Split::Vertical).unwrap();
        assert_eq!(layout.root().key(), Some(outer));
        assert_eq!(layout.ratio(outer), 0.3);

        // So does closing a pane that is not first on either side.
        layout.close(third);
        layout.close(fourth);
        assert_eq!(layout.root().key(), Some(outer));
        assert_eq!(layout.ratio(outer), 0.3);

        // Closing a pane that names it ends the split, and its ratio.
        layout.close(second);
        assert_eq!(layout.ratio(outer), 0.5);
        layout.split(first, Split::Horizontal);
        assert_ne!(layout.root().key(), Some(outer));
    }

    #[test]
    fn a_ratio_is_only_kept_for_a_split_in_the_layout() {
        let mut layout = PaneLayout::new();
        let first = layout.focused();
        let second = layout.split(first, Split::Horizontal).unwrap();
        let key = (first, second);
        for bad in [-0.1, 1.5, f64::NAN, f64::INFINITY] {
            layout.set_ratio(key, bad);
            assert_eq!(layout.ratio(key), 0.5);
        }
        layout.set_ratio((second, first), 0.2);
        assert_eq!(layout.ratio((second, first)), 0.5);
        layout.set_ratio(key, 0.8);
        assert_eq!(layout.ratio(key), 0.8);
    }

    #[test]
    fn a_split_of_a_pane_not_in_the_layout_shows_nothing() {
        let mut layout = PaneLayout::new();
        let tab = TabId::new();
        assert_eq!(layout.split_to_show(PaneId(7), Split::Horizontal, tab), None);
        assert_eq!(layout.pane_of(tab), None);
        assert!(!layout.is_split());
    }
}
