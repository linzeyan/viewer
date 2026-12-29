//! The order of the tabs, and which of them share the window. Knows nothing about pictures.

use std::ops::Range;

use crate::viewport::ScreenRect;

/// Side by side, in two rows of two.
pub const MAX_PANES: usize = 4;

struct Tab<T> {
    item: T,
    /// Shares the window with the tab on its left.
    joined: bool,
}

/// Neighbouring tabs that are joined form a group: they are shown together, side by side.
pub struct Tabs<T> {
    tabs: Vec<Tab<T>>,
    active: usize,
}

impl<T> Tabs<T> {
    pub const fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        self.tabs.get(index).map(|tab| &tab.item)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        self.tabs.get_mut(index).map(|tab| &mut tab.item)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.tabs.iter().map(|tab| &tab.item)
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.tabs.iter_mut().map(|tab| &mut tab.item)
    }

    /// The tabs shown together with the tab at `index`.
    pub fn group(&self, index: usize) -> Range<usize> {
        if index >= self.tabs.len() {
            return 0..0;
        }
        let start = (0..=index)
            .rev()
            .find(|&i| !self.tabs[i].joined)
            .unwrap_or(0);
        let end = (index + 1..self.tabs.len())
            .find(|&i| !self.tabs[i].joined)
            .unwrap_or(self.tabs.len());
        start..end
    }

    /// What the window shows.
    pub fn visible(&self) -> Range<usize> {
        self.group(self.active)
    }

    /// Adds a tab at the end and shows it.
    pub fn push(&mut self, item: T) {
        self.tabs.push(Tab {
            item,
            joined: false,
        });
        self.active = self.tabs.len() - 1;
    }

    pub fn select(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
        }
    }

    /// Selects the next (1) or previous (-1) tab, going around at the ends.
    pub fn step(&mut self, delta: isize) {
        if !self.tabs.is_empty() {
            let next = self.active as isize + delta;
            self.active = next.rem_euclid(self.tabs.len() as isize) as usize;
        }
    }

    /// Takes a tab out. If it was the active one, a tab it was shown with takes over, else the
    /// one on its right, else the one on its left.
    pub fn remove(&mut self, index: usize) -> Option<T> {
        if index >= self.tabs.len() {
            return None;
        }
        let group = self.group(index);
        let next = if index != self.active {
            self.active - usize::from(index < self.active)
        } else if index + 1 == group.end && group.len() > 1 {
            index - 1
        } else {
            index.min((self.tabs.len() - 1).saturating_sub(1))
        };
        if index == group.start && index + 1 < group.end {
            self.tabs[index + 1].joined = false;
        }
        self.active = next;
        Some(self.tabs.remove(index).item)
    }

    /// Whether the tab at `index` can be put next to what the window shows.
    pub fn can_join(&self, index: usize) -> bool {
        let visible = self.visible();
        index < self.tabs.len() && !visible.contains(&index) && visible.len() < MAX_PANES
    }

    /// Shows the tab at `index` next to what the window shows. The active tab stays active.
    pub fn join(&mut self, index: usize) {
        if !self.can_join(index) {
            return;
        }
        let active = self.active;
        // Its old group closes up, and `active` moves along if the tab was on its left.
        let from_left = index < active;
        let Some(item) = self.remove(index) else {
            return;
        };
        self.active = active - usize::from(from_left);
        let end = self.visible().end;
        self.tabs.insert(end, Tab { item, joined: true });
    }

    /// Takes the tab at `index` out of its group. It stays open, right after the others.
    pub fn leave(&mut self, index: usize) {
        let group = self.group(index);
        if group.len() < 2 {
            return;
        }
        let was_active = index == self.active;
        let Some(item) = self.remove(index) else {
            return;
        };
        let end = group.end - 1;
        self.tabs.insert(
            end,
            Tab {
                item,
                joined: false,
            },
        );
        if self.active >= end {
            self.active += 1;
        }
        if was_active {
            self.active = end;
        }
    }

    /// Every tab in the group of `index` gets the window to itself again.
    pub fn separate(&mut self, index: usize) {
        for i in self.group(index) {
            self.tabs[i].joined = false;
        }
    }
}

/// Divides `space` between `count` panes, `gap` pixels apart: one fills it, two share the width,
/// three and four sit in two rows of two.
pub fn areas(space: ScreenRect, count: usize, gap: u32) -> Vec<ScreenRect> {
    let columns = count.clamp(1, 2) as u32;
    let rows = if count > 2 { 2 } else { 1 };
    // Whole pixels: the last column and row get what is left over.
    let part = |start: i32, length: u32, parts: u32, i: u32| {
        let one = length.saturating_sub(gap * (parts - 1)) / parts;
        let from = i * (one + gap);
        let size = if i + 1 == parts {
            length.saturating_sub(from)
        } else {
            one
        };
        (start + from as i32, size)
    };
    (0..count as u32)
        .map(|i| {
            let (x, w) = part(space.x, space.w, columns, i % columns);
            let (y, h) = part(space.y, space.h, rows, i / columns);
            ScreenRect { x, y, w, h }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `|` separates what is not shown together; `*` marks the active tab.
    fn tabs(text: &str) -> Tabs<char> {
        let mut tabs = Tabs::new();
        let mut active = 0;
        for group in text.split('|') {
            let mut joined = false;
            for c in group.chars() {
                if c == '*' {
                    active = tabs.len() - 1;
                } else {
                    tabs.push(c);
                    tabs.tabs.last_mut().unwrap().joined = joined;
                    joined = true;
                }
            }
        }
        tabs.active = active;
        tabs
    }

    fn text(tabs: &Tabs<char>) -> String {
        let mut text = String::new();
        for (i, tab) in tabs.tabs.iter().enumerate() {
            if i > 0 && !tab.joined {
                text.push('|');
            }
            text.push(tab.item);
            if i == tabs.active {
                text.push('*');
            }
        }
        text
    }

    fn after(start: &str, change: impl FnOnce(&mut Tabs<char>)) -> String {
        let mut tabs = tabs(start);
        change(&mut tabs);
        text(&tabs)
    }

    #[test]
    fn a_new_tab_is_shown_on_its_own_even_when_others_are_side_by_side() {
        assert_eq!(after("a*b", |t| t.push('c')), "ab|c*");
    }

    #[test]
    fn stepping_goes_around() {
        assert_eq!(after("a|b|c*", |t| t.step(1)), "a*|b|c");
        assert_eq!(after("a*|b|c", |t| t.step(-1)), "a|b|c*");
        let mut none = Tabs::<char>::new();
        none.step(1);
        assert_eq!(none.visible(), 0..0);
    }

    #[test]
    fn closing_keeps_the_picture_being_looked_at() {
        assert_eq!(after("a|b*|c", |t| assert!(t.remove(0).is_some())), "b*|c");
        assert_eq!(after("a|b*|c", |t| assert!(t.remove(2).is_some())), "a|b*");
    }

    #[test]
    fn closing_the_active_tab_goes_right_then_left() {
        assert_eq!(after("a|b*|c", |t| assert!(t.remove(1).is_some())), "a|c*");
        assert_eq!(after("a|b*", |t| assert!(t.remove(1).is_some())), "a*");
        assert_eq!(after("a*", |t| assert!(t.remove(0).is_some())), "");
    }

    #[test]
    fn closing_one_of_a_group_stays_in_the_group() {
        assert_eq!(
            after("x|ab*|c", |t| assert!(t.remove(2).is_some())),
            "x|a*|c"
        );
        assert_eq!(
            after("x|a*b|c", |t| assert!(t.remove(1).is_some())),
            "x|b*|c",
            "b is not joined to x now"
        );
        assert_eq!(
            after("x|ab*c|d", |t| assert!(t.remove(2).is_some())),
            "x|ac*|d"
        );
    }

    #[test]
    fn joining_puts_a_tab_next_to_what_is_shown() {
        assert_eq!(after("a*|b|c", |t| t.join(2)), "a*c|b");
        assert_eq!(after("a|b|c*", |t| t.join(0)), "b|c*a");
        assert_eq!(after("ab*|c", |t| t.join(2)), "ab*c");
    }

    #[test]
    fn joining_takes_a_tab_out_of_another_group() {
        assert_eq!(after("ab|c*", |t| t.join(0)), "b|c*a");
        assert_eq!(after("abc|d*", |t| t.join(1)), "ac|d*b");
        assert_eq!(after("d*|abc", |t| t.join(1)), "d*a|bc");
    }

    #[test]
    fn four_at_most_and_never_with_itself() {
        assert_eq!(after("abcd*|e", |t| t.join(4)), "abcd*|e");
        assert_eq!(after("ab*|c", |t| t.join(0)), "ab*|c");
        assert_eq!(after("a*", |t| t.join(7)), "a*");
    }

    #[test]
    fn leaving_a_group_keeps_the_tab_open_next_to_it() {
        assert_eq!(after("ab*c|d", |t| t.leave(0)), "b*c|a|d");
        assert_eq!(after("ab*c|d", |t| t.leave(1)), "ac|b*|d");
        assert_eq!(after("ab*c|d", |t| t.leave(2)), "ab*|c|d");
        assert_eq!(after("ab|c|d*", |t| t.leave(0)), "b|a|c|d*");
        assert_eq!(after("a*|b", |t| t.leave(0)), "a*|b");
    }

    #[test]
    fn separating_ends_one_group_only() {
        assert_eq!(after("ab*c|de", |t| t.separate(0)), "a|b*|c|de");
    }

    const SPACE: ScreenRect = ScreenRect {
        x: 0,
        y: 36,
        w: 1001,
        h: 601,
    };

    #[test]
    fn panes_fill_the_space_without_overlapping() {
        assert_eq!(areas(SPACE, 1, 4), [SPACE]);
        assert_eq!(areas(SPACE, 0, 4), []);
        for count in 2..=4 {
            let areas = areas(SPACE, count, 4);
            assert_eq!(areas.len(), count);
            assert_eq!((areas[0].x, areas[0].y), (0, 36));
            // The second one starts a gap after the first and ends at the right edge.
            assert_eq!(areas[1].x, areas[0].w as i32 + 4);
            assert_eq!(areas[1].x as u32 + areas[1].w, 1001);
            assert_eq!(areas[0].y, areas[1].y);
        }
        let four = areas(SPACE, 4, 4);
        assert_eq!(four[2].y, 36 + four[0].h as i32 + 4);
        assert_eq!(four[2].y as u32 - 36 + four[2].h, 601);
        assert_eq!((four[3].x, four[3].y), (four[1].x, four[2].y));
    }

    #[test]
    fn a_tiny_window_does_not_overflow() {
        let tiny = ScreenRect {
            x: 0,
            y: 0,
            w: 1,
            h: 0,
        };
        assert_eq!(areas(tiny, 4, 4).len(), 4);
    }
}
