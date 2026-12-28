//! Layout of the session area: tabs, or 2 / 4 sessions side by side
//! ("Vue côte à côte"), and detached windows.

/// Arrangement of the session area.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// One session at a time (tab bar).
    #[default]
    Tabs,
    /// Two sessions side by side (vertical split).
    Columns,
    /// Two sessions one above the other (horizontal split).
    Rows,
    /// Four sessions in a 2 x 2 grid.
    Grid,
}

impl Mode {
    pub fn key(self) -> &'static str {
        match self {
            Mode::Tabs => "tabs",
            Mode::Columns => "columns",
            Mode::Rows => "rows",
            Mode::Grid => "grid",
        }
    }

    pub fn from_key(key: &str) -> Mode {
        match key {
            "columns" => Mode::Columns,
            "rows" => Mode::Rows,
            "grid" => Mode::Grid,
            _ => Mode::Tabs,
        }
    }

    /// Number of panes.
    pub fn panes(self) -> usize {
        match self {
            Mode::Tabs => 1,
            Mode::Columns | Mode::Rows => 2,
            Mode::Grid => 4,
        }
    }

    fn grid(self) -> (usize, usize) {
        match self {
            Mode::Tabs => (1, 1),
            Mode::Columns => (2, 1),
            Mode::Rows => (1, 2),
            Mode::Grid => (2, 2),
        }
    }
}

/// Rectangle in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    /// The rectangle shrunk by `top` at the top and `border` on every side.
    pub fn inset(&self, top: f32, border: f32) -> Rect {
        Rect {
            x: self.x + border,
            y: self.y + top + border,
            w: (self.w - 2.0 * border).max(0.0),
            h: (self.h - top - 2.0 * border).max(0.0),
        }
    }
}

/// Pane rectangles of `mode` in `area` (row by row), separated by `gap`;
/// whole pixels, the last row / column takes the rounding remainder.
pub fn rects(mode: Mode, area: Rect, gap: f32) -> Vec<Rect> {
    let (cols, rows) = mode.grid();
    let cell = |start: f32, len: f32, n: usize, i: usize| {
        let size = ((len - gap * (n - 1) as f32) / n as f32).floor().max(0.0);
        let pos = start + i as f32 * (size + gap);
        let size = if i + 1 == n { (start + len - pos).max(0.0) } else { size };
        (pos, size)
    };
    let mut out = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let (y, h) = cell(area.y, area.h, rows, r);
        for c in 0..cols {
            let (x, w) = cell(area.x, area.w, cols, c);
            out.push(Rect { x, y, w, h });
        }
    }
    out
}

/// Sessions shown in the panes of the side-by-side view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tiling {
    pub mode: Mode,
    /// Session id of each pane (None: empty pane).
    pub panes: Vec<Option<u64>>,
    /// Pane with the keyboard focus.
    pub focus: usize,
}

impl Tiling {
    pub fn tiled(&self) -> bool {
        self.mode != Mode::Tabs
    }

    /// Switches to `mode`: the sessions already shown keep their pane, the
    /// focused session stays visible, empty panes take the other open
    /// sessions (`open`: tab order, detached sessions excluded).
    pub fn set_mode(&mut self, mode: Mode, open: &[u64], focused: Option<u64>) {
        let n = mode.panes();
        let mut list: Vec<u64> = self.panes.iter().flatten().copied().filter(|id| open.contains(id)).collect();
        for id in focused.into_iter().chain(open.iter().copied()) {
            if !list.contains(&id) {
                list.push(id);
            }
        }
        if let Some(f) = focused {
            if let Some(pos) = list.iter().position(|&x| x == f).filter(|&p| p >= n) {
                list.remove(pos);
                list.insert(self.focus.min(n - 1), f);
            }
        }
        self.panes = (0..n).map(|i| list.get(i).copied()).collect();
        self.focus = focused.and_then(|f| self.pane_of(f)).unwrap_or(0);
        self.mode = mode;
    }

    pub fn pane_of(&self, id: u64) -> Option<usize> {
        self.panes.iter().position(|&p| p == Some(id))
    }

    pub fn focused(&self) -> Option<u64> {
        self.panes.get(self.focus).copied().flatten()
    }

    /// Shows `id` in `pane` and focuses it; a session already shown in another
    /// pane swaps places with the one it replaces.
    pub fn assign(&mut self, pane: usize, id: Option<u64>) {
        if pane >= self.panes.len() {
            return;
        }
        if let Some(other) = id.and_then(|id| self.pane_of(id)) {
            self.panes[other] = self.panes[pane];
        }
        self.panes[pane] = id;
        self.focus = pane;
    }

    /// Brings `id` forward (tab clicked): focuses its pane, or shows it in
    /// the focused pane.
    pub fn show(&mut self, id: u64) {
        match self.pane_of(id) {
            Some(p) => self.focus = p,
            None if !self.panes.is_empty() => {
                self.focus = self.focus.min(self.panes.len() - 1);
                self.panes[self.focus] = Some(id);
            }
            None => {}
        }
    }

    /// A session left the area (closed or detached): its pane takes the next
    /// open session that is not shown yet, or stays empty.
    pub fn remove(&mut self, id: u64, open: &[u64]) {
        if let Some(p) = self.pane_of(id) {
            self.panes[p] = None;
            self.panes[p] = open.iter().copied().find(|&x| x != id && self.pane_of(x).is_none());
        }
    }

    /// Sessions shown, pane order.
    pub fn shown(&self) -> impl Iterator<Item = u64> + '_ {
        self.panes.iter().flatten().copied()
    }
}

/// A tab dragged at least `threshold` pixels away from the tab bar (height
/// `bar`, pointer `y` relative to it) is detached when it is released.
pub fn dragged_out(y: f32, bar: f32, threshold: f32) -> bool {
    y < -threshold || y > bar + threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_split_the_area() {
        let area = Rect::new(10.0, 20.0, 801.0, 600.0);
        assert_eq!(rects(Mode::Tabs, area, 4.0), vec![area]);
        let c = rects(Mode::Columns, area, 4.0);
        assert_eq!(c, vec![Rect::new(10.0, 20.0, 398.0, 600.0), Rect::new(412.0, 20.0, 399.0, 600.0)]);
        let r = rects(Mode::Rows, area, 4.0);
        assert_eq!(r, vec![Rect::new(10.0, 20.0, 801.0, 298.0), Rect::new(10.0, 322.0, 801.0, 298.0)]);
        let g = rects(Mode::Grid, area, 4.0);
        assert_eq!(g.len(), 4);
        assert_eq!(g[3], Rect::new(412.0, 322.0, 399.0, 298.0));
        assert!(g[1].contains(500.0, 30.0) && !g[0].contains(500.0, 30.0));
        // The panes never overflow the area, even when it is tiny.
        for p in rects(Mode::Grid, Rect::new(0.0, 0.0, 3.0, 3.0), 4.0) {
            assert!(p.w >= 0.0 && p.h >= 0.0 && p.x + p.w <= 3.0 + 4.0);
        }
        assert_eq!(Rect::new(0.0, 0.0, 100.0, 50.0).inset(24.0, 2.0), Rect::new(2.0, 26.0, 96.0, 22.0));
    }

    #[test]
    fn mode_keys_round_trip() {
        for m in [Mode::Tabs, Mode::Columns, Mode::Rows, Mode::Grid] {
            assert_eq!(Mode::from_key(m.key()), m);
        }
        assert_eq!(Mode::from_key("?"), Mode::Tabs);
        assert_eq!(Mode::Grid.panes(), 4);
    }

    #[test]
    fn set_mode_fills_panes_and_keeps_focus() {
        let mut t = Tiling::default();
        t.set_mode(Mode::Columns, &[1, 2, 3], Some(2));
        assert_eq!(t.panes, vec![Some(2), Some(1)]);
        assert_eq!(t.focused(), Some(2));
        t.set_mode(Mode::Grid, &[1, 2, 3], Some(2));
        assert_eq!(t.panes, vec![Some(2), Some(1), Some(3), None]);
        // Back to two panes with the focus on a session of the second row.
        t.focus = 2;
        t.set_mode(Mode::Rows, &[1, 2, 3], Some(3));
        assert_eq!(t.panes, vec![Some(2), Some(3)]);
        assert_eq!(t.focus, 1);
        // Closed sessions are dropped.
        t.set_mode(Mode::Columns, &[3], Some(3));
        assert_eq!(t.panes, vec![Some(3), None]);
        assert!(t.tiled());
    }

    #[test]
    fn assign_swaps_and_show_focuses() {
        let mut t = Tiling::default();
        t.set_mode(Mode::Grid, &[1, 2, 3, 4], Some(1));
        t.assign(3, Some(1));
        assert_eq!(t.panes, vec![Some(4), Some(2), Some(3), Some(1)]);
        assert_eq!(t.focus, 3);
        t.assign(0, None);
        assert_eq!(t.panes[0], None);
        t.assign(9, Some(2));
        assert_eq!(t.focus, 0);
        t.show(2);
        assert_eq!(t.focus, 1);
        t.show(7);
        assert_eq!(t.panes[1], Some(7));
        assert_eq!(t.focused(), Some(7));
    }

    #[test]
    fn remove_refills_from_open_sessions() {
        let mut t = Tiling::default();
        t.set_mode(Mode::Columns, &[1, 2, 3], Some(1));
        t.remove(1, &[1, 2, 3]);
        assert_eq!(t.panes, vec![Some(3), Some(2)]);
        t.remove(3, &[2]);
        assert_eq!(t.panes, vec![None, Some(2)]);
        assert_eq!(t.shown().collect::<Vec<_>>(), vec![2]);
        t.remove(42, &[2]);
        assert_eq!(t.panes, vec![None, Some(2)]);
    }

    #[test]
    fn drag_out_threshold() {
        assert!(!dragged_out(10.0, 34.0, 40.0));
        assert!(!dragged_out(70.0, 34.0, 40.0));
        assert!(dragged_out(80.0, 34.0, 40.0));
        assert!(dragged_out(-50.0, 34.0, 40.0));
    }
}
