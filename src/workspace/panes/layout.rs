//! Which pane each of an agent's tabs is in, and in what order: the model
//! the panes are drawn from and dragged tabs are moved in, kept apart from
//! gpui so it can be tested on its own.

use crate::state::{self, PaneRecord};

/// Where a dragged tab would go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::workspace) enum Place {
    /// Into the row of pane `pane`, at `index` among its tabs without the
    /// dragged one.
    Bar { pane: usize, index: usize },
    /// Into pane `pane`, dropped on what it shows: at the end of its row.
    Pane { pane: usize },
    /// Into a new pane of its own, to the right or left of pane `pane`.
    Split { pane: usize, right: bool },
}

/// An agent's panes, left to right, each its tabs in the order they are
/// drawn: the session first, then the tabs of its `tab_order`, then those
/// opened for a file, in the order they were opened. Never empty.
#[derive(Clone, PartialEq, Debug)]
pub(in crate::workspace) struct Panes {
    panes: Vec<Vec<String>>,
    /// How much of the width each pane takes, relative to the others.
    shares: Vec<f32>,
    session: String,
    /// The tabs opened for a file, in the order they were opened.
    opened: Vec<String>,
}

impl Panes {
    /// The panes `saved` describes, holding the session `session`, the tabs
    /// in `ordered` and those `opened` for a file. A tab no pane names is in
    /// the first; a pane with none of these tabs is left out.
    pub(in crate::workspace) fn new(
        saved: &[PaneRecord],
        session: &str,
        ordered: &[String],
        opened: &[String],
    ) -> Self {
        let mut panes = vec![Vec::new(); saved.len().max(1)];
        let pane_of = |id: &str| {
            (saved.iter())
                .position(|pane| pane.tabs.iter().any(|tab| tab == id))
                .unwrap_or(0)
        };
        let tabs = std::iter::once(session).chain(ordered.iter().chain(opened).map(String::as_str));
        for id in tabs {
            panes[pane_of(id)].push(id.to_string());
        }
        let share = |index: usize| saved.get(index).map_or(1., |pane| pane.share);
        let (panes, shares) = (panes.into_iter().enumerate())
            .filter(|(_, tabs)| !tabs.is_empty())
            .map(|(index, tabs)| (tabs, share(index)))
            .unzip();
        Self {
            panes,
            shares,
            session: session.to_string(),
            opened: opened.to_vec(),
        }
    }

    pub(in crate::workspace) fn tabs(&self) -> &[Vec<String>] {
        &self.panes
    }

    /// How much of the width each pane takes, relative to the others.
    pub(in crate::workspace) fn shares(&self) -> &[f32] {
        &self.shares
    }

    pub(in crate::workspace) fn len(&self) -> usize {
        self.panes.len()
    }

    /// The pane tab `tab` is in.
    pub(in crate::workspace) fn pane_of(&self, tab: &str) -> Option<usize> {
        (self.panes.iter()).position(|pane| pane.iter().any(|id| id == tab))
    }

    /// The panes as drawn while `tab` is dragged to `place`: taken out of
    /// its pane and put where it would land in a row. A pane left empty
    /// stays, for the tab to come back to; `None` and a [`Place::Split`]
    /// put it nowhere yet.
    pub(in crate::workspace) fn preview(
        &self,
        tab: &str,
        place: Option<Place>,
    ) -> Vec<Vec<String>> {
        let mut panes = self.panes.clone();
        for pane in &mut panes {
            pane.retain(|id| id != tab);
        }
        let into = match place {
            Some(Place::Bar { pane, index }) => Some((pane, index)),
            Some(Place::Pane { pane }) => Some((pane, usize::MAX)),
            Some(Place::Split { .. }) | None => None,
        };
        if let Some((pane, index)) = into {
            if let Some(pane) = panes.get_mut(pane) {
                pane.insert(index.min(pane.len()), tab.to_string());
            }
        }
        for pane in &mut panes {
            self.arrange(pane);
        }
        panes
    }

    /// These panes once `tab` is put at `place`, without the panes that
    /// leaves empty. A split takes half the pane it splits. `None` for a
    /// tab they do not have.
    pub(in crate::workspace) fn moved(&self, tab: &str, place: Place) -> Option<Self> {
        self.pane_of(tab)?;
        let mut panes = self.preview(tab, Some(place));
        let mut shares = self.shares.clone();
        if let Place::Split { pane, right } = place {
            let pane = pane.min(panes.len() - 1);
            if panes[pane].is_empty() {
                // Its pane's only tab, beside itself: where it was.
                return Some(self.clone());
            }
            shares[pane] /= 2.;
            let at = pane + usize::from(right);
            panes.insert(at, vec![tab.to_string()]);
            shares.insert(at, shares[pane]);
        }
        let (panes, shares) = (panes.into_iter().zip(shares))
            .filter(|(tabs, _)| !tabs.is_empty())
            .unzip();
        Some(Self {
            panes,
            shares,
            ..self.clone()
        })
    }

    /// These panes with the columns in `order`: the pane drawn at `i` is
    /// `order[i]` of these, each as wide as the one it took the place of. A
    /// reorder list hands back exactly that, once the drag it was previewing
    /// ends on the list.
    ///
    /// `None` unless `order` names every pane exactly once.
    pub(in crate::workspace) fn ordered(&self, order: &[usize]) -> Option<Self> {
        let mut seen = vec![false; self.panes.len()];
        for &pane in order {
            if seen.get(pane).copied() != Some(false) {
                return None;
            }
            seen[pane] = true;
        }
        if seen.contains(&false) {
            return None;
        }
        let tabs = (order.iter())
            .map(|&pane| self.panes[pane].clone())
            .collect();
        let shares = (order.iter()).map(|&pane| self.shares[pane]).collect();
        Some(Self {
            panes: tabs,
            shares,
            ..self.clone()
        })
    }

    /// These panes with the divider after pane `divider` dragged to
    /// `pointer`, measured from the left of the row they are drawn in,
    /// `row` wide, with dividers `gap` wide. Neither pane beside it gets
    /// narrower than `min`.
    pub(in crate::workspace) fn resized(
        &self,
        divider: usize,
        pointer: f32,
        row: f32,
        gap: f32,
        min: f32,
    ) -> Self {
        let mut shares = self.shares.clone();
        if divider + 1 >= shares.len() {
            return self.clone();
        }
        let total: f32 = shares.iter().sum();
        let width = (row - gap * (shares.len() - 1) as f32).max(0.) / total;
        let start: f32 = (shares[..divider].iter())
            .map(|share| share * width + gap)
            .sum();
        let pair = (shares[divider] + shares[divider + 1]) * width;
        if pair < 2. * min {
            return self.clone();
        }
        let left = (pointer - start - gap / 2.).clamp(min, pair - min);
        let both = shares[divider] + shares[divider + 1];
        shares[divider] = both * left / pair;
        shares[divider + 1] = both - shares[divider];
        Self {
            shares,
            ..self.clone()
        }
    }

    /// What the agent record keeps of these panes: nothing for a view that
    /// is not split. Shares are kept as fractions of the panes' average.
    pub(in crate::workspace) fn saved(&self) -> Vec<PaneRecord> {
        if self.panes.len() < 2 {
            return Vec::new();
        }
        let mean = self.shares.iter().sum::<f32>() / self.shares.len() as f32;
        (self.panes.iter().zip(&self.shares))
            .map(|(tabs, share)| PaneRecord {
                tabs: tabs.clone(),
                share: share / mean,
            })
            .collect()
    }

    /// The tab order these panes show the tabs of `ordered` in, keeping the
    /// places of the tabs `previous` has that are missing now.
    pub(in crate::workspace) fn tab_order(
        &self,
        ordered: &[String],
        previous: &[String],
    ) -> Vec<String> {
        let mut order: Vec<String> = (self.panes.iter().flatten())
            .filter(|id| ordered.contains(id))
            .cloned()
            .collect();
        state::place_missing_tabs(&mut order, previous);
        order
    }

    /// `pane`'s tabs in the order they are drawn, keeping the order of the
    /// rest: the session first, tabs opened for a file last.
    fn arrange(&self, pane: &mut [String]) {
        let rank = |id: &String| match self.opened.iter().position(|opened| opened == id) {
            _ if *id == self.session => (0, 0),
            Some(opened) => (2, opened),
            None => (1, 0),
        };
        pane.sort_by_key(rank);
    }
}

/// The index a drag of `tab` over `hovered`, in the row `shown` as drawn
/// now, puts it at: before `hovered` over its left half, after it over its
/// right one. A tab drawn in the row already only moves once the pointer is
/// past the middle of the one it is passing, which keeps two tabs from
/// trading places on every move.
pub(in crate::workspace) fn hover_index(
    shown: &[String],
    tab: &str,
    hovered: &str,
    left_half: bool,
) -> Option<usize> {
    let at = (shown.iter())
        .filter(|id| *id != tab)
        .position(|id| id == hovered)?;
    let position = |id: &str| shown.iter().position(|shown| shown == id);
    match (position(tab), position(hovered)) {
        (Some(dragged), Some(hovered)) if hovered < dragged => left_half.then_some(at),
        (Some(_), _) => (!left_half).then_some(at + 1),
        (None, _) => Some(if left_half { at } else { at + 1 }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn saved(panes: &[&[&str]]) -> Vec<PaneRecord> {
        (panes.iter())
            .map(|tabs| PaneRecord {
                tabs: ids(tabs),
                share: 1.,
            })
            .collect()
    }

    /// Panes of the session "a", the shells t1 to t3 and the files o1, o2.
    fn panes(layout: &[&[&str]]) -> Panes {
        Panes::new(
            &saved(layout),
            "a",
            &ids(&["t1", "t2", "t3"]),
            &ids(&["o1", "o2"]),
        )
    }

    #[test]
    fn tabs_no_pane_names_are_in_the_first_and_empty_panes_are_left_out() {
        let split = panes(&[&["gone"], &["t2", "o1"]]);
        assert_eq!(
            split.tabs(),
            [ids(&["a", "t1", "t3", "o2"]), ids(&["t2", "o1"])]
        );
        let split = panes(&[&["a", "t1", "t2", "t3"], &["gone"], &["o1", "o2"]]);
        assert_eq!(
            split.tabs(),
            [ids(&["a", "t1", "t2", "t3"]), ids(&["o1", "o2"])]
        );
        assert_eq!(
            panes(&[]).tabs(),
            [ids(&["a", "t1", "t2", "t3", "o1", "o2"])]
        );
    }

    #[test]
    fn a_tab_moves_between_panes_and_the_pane_it_empties_goes() {
        let split = panes(&[&["a", "t1", "t3", "o1", "o2"], &["t2"]]);
        // Lifted, its pane stays for it to come back to.
        assert_eq!(split.preview("t2", None)[1], Vec::<String>::new());
        let place = Place::Bar { pane: 0, index: 1 };
        assert_eq!(
            split.preview("t2", Some(place))[0],
            ids(&["a", "t2", "t1", "t3", "o1", "o2"])
        );
        let moved = split.moved("t2", place).unwrap();
        assert_eq!(moved.tabs(), [ids(&["a", "t2", "t1", "t3", "o1", "o2"])]);
        assert_eq!(moved.saved(), [], "one pane is no split");
        assert!(split.moved("gone", place).is_none());
    }

    /// What a drag previews is what letting go makes, wherever in the row
    /// it is let go: the session stays first and the files last.
    #[test]
    fn the_preview_is_what_the_drop_makes() {
        let split = panes(&[&["a", "t1", "o1"], &["t2", "t3", "o2"]]);
        for (tab, pane, index) in [
            ("a", 1, 2),
            ("t2", 0, 0),
            ("t3", 0, 3),
            ("o2", 0, 0),
            ("o1", 1, 0),
        ] {
            let place = Place::Bar { pane, index };
            let mut preview = split.preview(tab, Some(place));
            preview.retain(|pane| !pane.is_empty());
            assert_eq!(
                split.moved(tab, place).unwrap().tabs(),
                preview,
                "{tab} to {place:?}"
            );
        }
        let moved = split.moved("a", Place::Bar { pane: 1, index: 2 }).unwrap();
        assert_eq!(
            moved.tabs(),
            [ids(&["t1", "o1"]), ids(&["a", "t2", "t3", "o2"])]
        );
        let moved = split.moved("o2", Place::Bar { pane: 0, index: 0 }).unwrap();
        assert_eq!(
            moved.tabs(),
            [ids(&["a", "t1", "o1", "o2"]), ids(&["t2", "t3"])]
        );
    }

    #[test]
    fn a_split_puts_the_tab_in_a_pane_of_its_own_beside_its_own() {
        let whole = panes(&[]);
        let right = whole
            .moved(
                "t1",
                Place::Split {
                    pane: 0,
                    right: true,
                },
            )
            .unwrap();
        assert_eq!(right.tabs()[1], ids(&["t1"]));
        let left = whole
            .moved(
                "t1",
                Place::Split {
                    pane: 0,
                    right: false,
                },
            )
            .unwrap();
        assert_eq!(left.tabs()[0], ids(&["t1"]));
        assert_eq!(left.saved().len(), 2);
        // A pane's only tab, split beside it, stays where it was.
        let split = panes(&[&["a", "t2", "t3", "o1", "o2"], &["t1"]]);
        let alone = split
            .moved(
                "t1",
                Place::Split {
                    pane: 1,
                    right: true,
                },
            )
            .unwrap();
        assert_eq!(alone, split);
    }

    #[test]
    fn a_split_halves_its_pane_and_a_pane_dropped_into_takes_it_at_its_end() {
        let split = panes(&[&["a", "t1", "t2"], &["t3", "o1", "o2"]]);
        let three = split
            .moved(
                "t1",
                Place::Split {
                    pane: 1,
                    right: false,
                },
            )
            .unwrap();
        assert_eq!(three.shares(), [1., 0.5, 0.5]);
        let saved: Vec<f32> = three.saved().iter().map(|pane| pane.share).collect();
        assert_eq!(saved, [1.5, 0.75, 0.75]);
        let into = split.moved("t1", Place::Pane { pane: 1 }).unwrap();
        assert_eq!(into.tabs()[1], ids(&["t3", "t1", "o1", "o2"]));
        // The pane it empties gives its width to the rest.
        let shell = into
            .moved(
                "t2",
                Place::Split {
                    pane: 0,
                    right: true,
                },
            )
            .unwrap();
        let back = shell.moved("t2", Place::Pane { pane: 2 }).unwrap();
        assert_eq!(back.shares(), [0.5, 1.]);
    }

    #[test]
    fn a_pane_moved_elsewhere_takes_its_tabs_and_its_width() {
        let mut records = saved(&[&["a", "t1"], &["t2"], &["t3", "o1"]]);
        records[0].share = 2.;
        let split = Panes::new(
            &records,
            "a",
            &ids(&["t1", "t2", "t3"]),
            &ids(&["o1", "o2"]),
        );
        // The order a drag of the first pane into the second's place ends in.
        let moved = split.ordered(&[1, 0, 2]).unwrap();
        assert_eq!(
            moved.tabs(),
            [ids(&["t2"]), ids(&["a", "t1", "o2"]), ids(&["t3", "o1"])]
        );
        assert_eq!(moved.shares(), [1., 2., 1.], "the width went with it");
        // The tab order follows the panes, as always.
        assert_eq!(
            moved.tab_order(&ids(&["t1", "t2", "t3"]), &[]),
            ids(&["t2", "t1", "t3"])
        );
        assert_eq!(moved.ordered(&[1, 0, 2]).unwrap(), split);
        // Any order the list reaches by swapping neighbours works too.
        assert_eq!(split.ordered(&[0, 1, 2]).unwrap(), split);
        assert_eq!(split.ordered(&[1, 2, 0]).unwrap().shares(), [1., 1., 2.]);
        assert!(split.ordered(&[0, 1]).is_none(), "a pane left out");
        assert!(split.ordered(&[0, 1, 1]).is_none(), "a pane twice");
        assert!(split.ordered(&[0, 1, 2, 0]).is_none(), "a pane too many");
    }

    #[test]
    fn a_divider_moves_with_the_pointer_and_keeps_its_panes_wide_enough() {
        // Three panes of 100 in a row of 310, with dividers of 5.
        let split = panes(&[&["a"], &["t1"], &["t2", "t3", "o1", "o2"]]);
        let widths = |panes: Panes| -> Vec<f32> {
            panes
                .shares()
                .iter()
                .map(|share| (share * 100.).round())
                .collect()
        };
        // The divider's middle goes to the pointer; the second pane gives up
        // what the first takes.
        assert_eq!(
            widths(split.resized(0, 157.5, 310., 5., 20.)),
            [155., 45., 100.]
        );
        assert_eq!(
            widths(split.resized(1, 1000., 310., 5., 20.)),
            [100., 180., 20.]
        );
        assert_eq!(
            split.resized(2, 0., 310., 5., 20.),
            split,
            "no divider after the last"
        );
    }

    #[test]
    fn the_order_follows_the_panes_and_keeps_missing_tabs() {
        let split = panes(&[&["a", "t2"], &["t1", "t3", "o1"]]);
        let order = split.tab_order(
            &ids(&["t1", "t2", "t3"]),
            &ids(&["ext:x", "t1", "t2", "t3"]),
        );
        assert_eq!(order, ids(&["ext:x", "t2", "t1", "t3"]));
    }

    #[test]
    fn a_hovered_tab_is_passed_once_past_its_middle() {
        let row = ids(&["a", "t1", "t2", "t3"]);
        // Dragging t1 rightwards over t2: past t2's middle only.
        assert_eq!(hover_index(&row, "t1", "t2", true), None);
        assert_eq!(hover_index(&row, "t1", "t2", false), Some(2));
        // Leftwards over the session.
        assert_eq!(hover_index(&row, "t3", "a", false), None);
        assert_eq!(hover_index(&row, "t3", "t1", true), Some(1));
        // Come from another row: whichever half it is over.
        let row = ids(&["a", "t1"]);
        assert_eq!(hover_index(&row, "x", "t1", true), Some(1));
        assert_eq!(hover_index(&row, "x", "t1", false), Some(2));
    }

    #[test]
    fn tabs_opened_for_a_file_are_not_saved() {
        let record = PaneRecord {
            tabs: ids(&["t1", "opened:x"]),
            share: 1.,
        };
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(json, r#"{"tabs":["t1"]}"#);
        let read: PaneRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(read.share, 1., "a pane saved before widths were");
    }
}
