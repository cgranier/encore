//! Put the tiled windows of a dwindle workspace back where they were saved.
//!
//! Restore launches windows with a `workspace N silent` rule and Hyprland's
//! dwindle layout inserts each one wherever a new window goes, so the
//! workspace ends up with the right windows in the wrong tree. This module
//! plans how to rebuild the tree; `hypr::run_tiling` runs the plan. Nothing
//! here talks to Hyprland, so all of it is tested without one.
//!
//! What the plan rests on (Hyprland 0.56.2,
//! `src/layout/algorithm/tiled/dwindle/DwindleAlgorithm.cpp`, `addTarget`):
//!
//! - With the default `dwindle:use_active_for_splits = true`, a window
//!   inserted into a workspace that is not shown splits the leaf closest to
//!   the *pointer* (this is what a launched window does, and the bug).
//! - With `use_active_for_splits = false` it splits `getFirstNode()`: the
//!   oldest node of the workspace's tree, which may be a split, in which case
//!   the new window goes beside that whole subtree. No pointer involved. This
//!   holds for any workspace that is not the focused monitor's active one.
//! - On the focused monitor's active workspace it splits the tiled window
//!   under the pointer; if a *floating* window is under the pointer, the first
//!   leaf of the tree instead.
//! - The new split is side by side when the tile is wider than
//!   `h * split_width_multiplier` (0.1..3), the new window goes first with
//!   `force_split = 1` and second with `2`, and the split gets
//!   `default_split_ratio`. With `preserve_split` the direction then stays.
//! - Floating a tiled window (`hl.dsp.window.float`) takes it out of the tree
//!   (its sibling takes the parent's place); un-floating it inserts it again
//!   by the rules above. Neither moves focus or the pointer.
//! - Resizing a tiled window (`hl.dsp.window.resize`, relative) moves the
//!   split of its nearest side-by-side ancestor by `dx` pixels and that of
//!   its nearest top/bottom ancestor by `dy`.
//! - `layoutmsg` always goes to the focused monitor's active workspace, and
//!   `window.swap` and moving a window in a direction warp the pointer, so
//!   none of them is used.
//!
//! The plan floats every window but one and un-floats them one by one, each
//! with the dwindle options set (for the duration of one Lua eval, see
//! `hypr::run_tiling`) to give the direction, side and ratio it needs. Where
//! it lands is the oldest node, so the order of insertions and some
//! detours (floating a window again so that another node becomes the oldest)
//! are found by a breadth-first search. Everything is simulated first, with
//! the same rules, and a plan is only returned if the simulation reaches
//! the target.

use std::collections::{HashMap, HashSet, VecDeque};

/// Ratios outside this range are clamped by dwindle.
pub const MIN_RATIO: f64 = 0.1;
pub const MAX_RATIO: f64 = 1.9;
/// `split_width_multiplier` bounds: the values used to force a direction.
// Lua numbers are doubles. Hyprland 0.57 compares them against a float
// minimum, so the double literal 0.1 is slightly too small.
pub(crate) const MULT_SIDE: f64 = 0.1_f32 as f64;
pub(crate) const MULT_STACK: f64 = 3.0;
/// How clearly a tile must be on one side of a multiplier.
const ASPECT_MARGIN: f64 = 2.0;
/// How far inside a window the pointer must be (beyond the border grab
/// area) for that window to be the one under it.
const POINTER_MARGIN: f64 = 4.0;
/// Edge-to-edge distance under which two rectangles count as touching.
const EDGE_TOLERANCE: f64 = 3.0;
/// Search budget.
const SEARCH_STATES: usize = 200_000;
const SEARCH_TIME: std::time::Duration = std::time::Duration::from_millis(1500);
/// Goal states tried before giving up when realizing them fails.
const SEARCH_GOALS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    /// From `hyprctl` `at` and `size`.
    pub fn from_hypr(at: [i32; 2], size: [i32; 2]) -> Self {
        Self::new(at[0] as f64, at[1] as f64, size[0] as f64, size[1] as f64)
    }

    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    fn inflate(&self, d: f64) -> Rect {
        Rect::new(self.x - d, self.y - d, self.w + 2.0 * d, self.h + 2.0 * d)
    }

    /// Inside, at least `m` from every edge (a negative `m` grows the box).
    pub fn holds(&self, p: (f64, f64), m: f64) -> bool {
        p.0 >= self.x + m
            && p.0 <= self.right() - m
            && p.1 >= self.y + m
            && p.1 <= self.bottom() - m
    }

    /// Squared distance from a point to the rectangle, zero inside or on it.
    fn dist2(&self, p: (f64, f64)) -> f64 {
        let dx = (self.x - p.0).max(0.0).max(p.0 - self.right());
        let dy = (self.y - p.1).max(0.0).max(p.1 - self.bottom());
        dx * dx + dy * dy
    }

    /// Every edge within `tol` pixels of the other's.
    pub fn close_to(&self, o: &Rect, tol: f64) -> bool {
        (self.x - o.x).abs() <= tol
            && (self.y - o.y).abs() <= tol
            && (self.right() - o.right()).abs() <= tol
            && (self.bottom() - o.bottom()).abs() <= tol
    }

    fn bounding(rects: &[Rect]) -> Rect {
        let x = rects.iter().map(|r| r.x).fold(f64::INFINITY, f64::min);
        let y = rects.iter().map(|r| r.y).fold(f64::INFINITY, f64::min);
        let r = rects
            .iter()
            .map(|r| r.right())
            .fold(f64::NEG_INFINITY, f64::max);
        let b = rects
            .iter()
            .map(|r| r.bottom())
            .fold(f64::NEG_INFINITY, f64::max);
        Rect::new(x, y, r - x, b - y)
    }
}

/// The user's dwindle settings (what they are outside the plan's eval).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DwindleConfig {
    pub force_split: i64,
    pub preserve_split: bool,
    pub smart_split: bool,
    pub use_active_for_splits: bool,
    pub split_width_multiplier: f64,
    pub default_split_ratio: f64,
    /// `general:border_size`: windows sit this far inside their tile.
    pub border: f64,
    /// `general:gaps_in`: extra inset on edges shared with another tile.
    pub gaps_in: f64,
    /// How far outside a window the pointer still hits it:
    /// `border_size + extend_border_grab_area` with `resize_on_border`, else 0.
    pub grab: f64,
}

impl Default for DwindleConfig {
    /// Hyprland's defaults.
    fn default() -> Self {
        Self {
            force_split: 0,
            preserve_split: false,
            smart_split: false,
            use_active_for_splits: true,
            split_width_multiplier: 1.0,
            default_split_ratio: 1.0,
            border: 1.0,
            gaps_in: 5.0,
            grab: 0.0,
        }
    }
}

impl DwindleConfig {
    /// Whether a tile of this size gets a side-by-side split when a window
    /// is inserted into it with the user's settings.
    fn splits_side_by_side(&self, b: &Rect) -> bool {
        b.w > b.h * self.split_width_multiplier
    }

    /// The settings in force while a plan runs: `preserve_split` on (so the
    /// forced directions stay), `smart_split` off.
    fn during_plan(&self) -> DwindleConfig {
        DwindleConfig {
            preserve_split: true,
            smart_split: false,
            use_active_for_splits: false,
            ..*self
        }
    }
}
#[derive(Debug, Clone, PartialEq)]
pub enum Tree {
    Leaf(usize),
    Split {
        side_by_side: bool,
        ratio: f64,
        first: Box<Tree>,
        second: Box<Tree>,
    },
}

impl Tree {
    pub fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<usize>) {
        match self {
            Tree::Leaf(w) => out.push(*w),
            Tree::Split { first, second, .. } => {
                first.collect(out);
                second.collect(out);
            }
        }
    }

    /// Drop the leaves `keep` rejects the way dwindle removes a window: its
    /// sibling takes the parent's place and keeps its own ratios.
    pub fn prune(self, keep: &dyn Fn(usize) -> bool) -> Option<Tree> {
        match self {
            Tree::Leaf(w) => keep(w).then_some(Tree::Leaf(w)),
            Tree::Split {
                side_by_side,
                ratio,
                first,
                second,
            } => match (first.prune(keep), second.prune(keep)) {
                (Some(a), Some(b)) => Some(Tree::Split {
                    side_by_side,
                    ratio,
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(a), None) => Some(a),
                (None, b) => b,
            },
        }
    }

    /// Renumber the leaves.
    pub fn map_leaves(self, f: &dyn Fn(usize) -> usize) -> Tree {
        match self {
            Tree::Leaf(w) => Tree::Leaf(f(w)),
            Tree::Split {
                side_by_side,
                ratio,
                first,
                second,
            } => Tree::Split {
                side_by_side,
                ratio,
                first: Box::new(first.map_leaves(f)),
                second: Box::new(second.map_leaves(f)),
            },
        }
    }
}

/// Split a tile in two the way dwindle does.
fn split_box(b: &Rect, side_by_side: bool, ratio: f64) -> (Rect, Rect) {
    if side_by_side {
        let first = b.w / 2.0 * ratio;
        (
            Rect::new(b.x, b.y, first, b.h),
            Rect::new(b.x + first, b.y, b.w - first, b.h),
        )
    } else {
        let first = b.h / 2.0 * ratio;
        (
            Rect::new(b.x, b.y, b.w, first),
            Rect::new(b.x, b.y + first, b.w, b.h - first),
        )
    }
}

/// The window rectangle (`at`/`size`) of a tile: the border all round, plus
/// `gaps_in` on every edge that is not on the edge of the work area.
fn window_rect(tile: &Rect, work: &Rect, cfg: &DwindleConfig) -> Rect {
    let inner = |a: f64, b: f64| {
        if (a - b).abs() > 0.5 {
            cfg.gaps_in
        } else {
            0.0
        }
    };
    let l = cfg.border + inner(tile.x, work.x);
    let t = cfg.border + inner(tile.y, work.y);
    let r = cfg.border + inner(tile.right(), work.right());
    let b = cfg.border + inner(tile.bottom(), work.bottom());
    Rect::new(tile.x + l, tile.y + t, tile.w - l - r, tile.h - t - b)
}

/// Rebuild a dwindle tree from the window rectangles of one workspace by
/// recursive guillotine cuts. `None` if the rectangles cannot be cut apart
/// (overlapping or not tiled).
///
/// When a tile can be cut both ways (a 2x2 grid) the cut dwindle would make
/// for that shape is chosen; when there are several cuts along one axis
/// (three columns) the first one is, which gives the caterpillar shape
/// dwindle grows by default. Ratios come from the middle of the gap between
/// the two sides, against the tile, which is the windows' bounding box grown
/// by the border.
pub fn infer_tree(rects: &[Rect], cfg: &DwindleConfig) -> Option<Tree> {
    if rects.is_empty() {
        return None;
    }
    let ids: Vec<usize> = (0..rects.len()).collect();
    let tile = Rect::bounding(rects).inflate(cfg.border);
    infer(rects, &ids, tile, cfg)
}

fn infer(rects: &[Rect], ids: &[usize], tile: Rect, cfg: &DwindleConfig) -> Option<Tree> {
    if ids.len() == 1 {
        return Some(Tree::Leaf(ids[0]));
    }
    let prefer_side = cfg.splits_side_by_side(&tile);
    let axes = if prefer_side {
        [true, false]
    } else {
        [false, true]
    };
    for side_by_side in axes {
        let lo = |r: &Rect| if side_by_side { r.x } else { r.y };
        let hi = |r: &Rect| if side_by_side { r.right() } else { r.bottom() };
        let mut cuts: Vec<f64> = ids.iter().map(|&i| hi(&rects[i])).collect();
        cuts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        cuts.dedup_by(|a, b| (*a - *b).abs() <= EDGE_TOLERANCE);
        for cut in cuts {
            let (a, b): (Vec<usize>, Vec<usize>) = ids
                .iter()
                .partition(|&&i| hi(&rects[i]) <= cut + EDGE_TOLERANCE);
            if a.is_empty()
                || b.is_empty()
                || b.iter().any(|&i| lo(&rects[i]) < cut - EDGE_TOLERANCE)
            {
                continue;
            }
            let end_a = a
                .iter()
                .map(|&i| hi(&rects[i]))
                .fold(f64::NEG_INFINITY, f64::max);
            let start_b = b
                .iter()
                .map(|&i| lo(&rects[i]))
                .fold(f64::INFINITY, f64::min);
            let mid = (end_a + start_b) / 2.0;
            let (start, len) = if side_by_side {
                (tile.x, tile.w)
            } else {
                (tile.y, tile.h)
            };
            let ratio = (2.0 * (mid - start) / len).clamp(MIN_RATIO, MAX_RATIO);
            let (ta, tb) = split_box(&tile, side_by_side, ratio);
            return Some(Tree::Split {
                side_by_side,
                ratio,
                first: Box::new(infer(rects, &a, ta, cfg)?),
                second: Box::new(infer(rects, &b, tb, cfg)?),
            });
        }
    }
    None
}

/// Window rectangles of `tree` laid out in `work`, per leaf.
pub fn layout_rects(tree: &Tree, work: Rect, cfg: &DwindleConfig) -> Vec<(usize, Rect)> {
    fn walk(t: &Tree, tile: Rect, work: &Rect, cfg: &DwindleConfig, out: &mut Vec<(usize, Rect)>) {
        match t {
            Tree::Leaf(w) => out.push((*w, window_rect(&tile, work, cfg))),
            Tree::Split {
                side_by_side,
                ratio,
                first,
                second,
            } => {
                let (a, b) = split_box(&tile, *side_by_side, *ratio);
                walk(first, a, work, cfg, out);
                walk(second, b, work, cfg, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, work, &work, cfg, &mut out);
    out
}

/// Recover the work area (the root tile) from the windows filling it.
pub fn work_area(rects: &[Rect], cfg: &DwindleConfig) -> Option<Rect> {
    (!rects.is_empty()).then(|| Rect::bounding(rects).inflate(cfg.border))
}

// ---- simulation ---------------------------------------------------------

#[derive(Debug, Clone)]
enum Kind {
    Leaf(usize),
    /// `top` is dwindle's `splitTop`: true for a top/bottom split.
    Split {
        top: bool,
        ratio: f64,
        ch: [usize; 2],
    },
}

#[derive(Debug, Clone)]
struct Node {
    parent: Option<usize>,
    kind: Kind,
    tile: Rect,
}

/// Where an un-floated window goes while a plan runs (dwindle options
/// overridden as in [`DwindleConfig::during_plan`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Placement {
    /// Any workspace that is not the focused monitor's active one: the
    /// oldest node of the tree.
    FirstNode,
    /// The focused monitor's active workspace: the tiled window under the
    /// pointer; the first leaf instead while one of the plan's floating
    /// windows covers the pointer, or when the pointer is on another monitor.
    Visible { pointer: (f64, f64), monitor: Rect },
}

/// One step of a plan, on window indices.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Take the window out of the tree.
    Float(usize),
    /// Make the (floating) window cover the whole monitor, so that it is
    /// what lies under the pointer.
    Cover(usize),
    /// Put the window back, with the dwindle options set so that the new
    /// split is side by side or not, the window goes first or second, and
    /// the split gets `ratio`. With `near_pointer` it lands next to the leaf
    /// closest to the pointer (`use_active_for_splits` back on for this one
    /// insertion) instead of by [`Placement`].
    Insert {
        win: usize,
        side_by_side: bool,
        new_first: bool,
        ratio: f64,
        near_pointer: bool,
    },
    /// Move the window's nearest side-by-side split by `dx` and its nearest
    /// top/bottom split by `dy`.
    Resize { win: usize, dx: f64, dy: f64 },
}

/// A model of one workspace's `CDwindleAlgorithm`: the nodes in the order of
/// `m_dwindleNodesData` and the insert, remove and resize rules.
#[derive(Debug, Clone)]
pub struct Sim {
    nodes: Vec<Option<Node>>,
    order: Vec<usize>,
    work: Rect,
    cfg: DwindleConfig,
    /// Floating windows that cover the monitor (visible workspace only).
    covers: Vec<usize>,
    /// Where the pointer is, for `near_pointer` insertions.
    pub pointer: Option<(f64, f64)>,
}

impl Sim {
    pub fn new(work: Rect, cfg: DwindleConfig) -> Self {
        Self {
            nodes: Vec::new(),
            order: Vec::new(),
            work,
            cfg,
            covers: Vec::new(),
            pointer: None,
        }
    }

    fn n(&self, id: usize) -> &Node {
        self.nodes[id].as_ref().expect("live node")
    }

    fn nm(&mut self, id: usize) -> &mut Node {
        self.nodes[id].as_mut().expect("live node")
    }

    fn alloc(&mut self, node: Node) -> usize {
        self.nodes.push(Some(node));
        let id = self.nodes.len() - 1;
        self.order.push(id);
        id
    }

    fn erase(&mut self, id: usize) {
        self.nodes[id] = None;
        self.order.retain(|&o| o != id);
    }

    fn root(&self) -> Option<usize> {
        self.order
            .iter()
            .copied()
            .find(|&id| self.n(id).parent.is_none())
    }

    fn leaf(&self, win: usize) -> Option<usize> {
        self.order
            .iter()
            .copied()
            .find(|&id| matches!(self.n(id).kind, Kind::Leaf(w) if w == win))
    }

    fn leaves(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.order.iter().filter_map(|&id| match self.n(id).kind {
            Kind::Leaf(w) => Some((id, w)),
            _ => None,
        })
    }

    pub fn contains(&self, win: usize) -> bool {
        self.leaf(win).is_some()
    }

    /// The leaf closest to `p`, ties to the earliest (`getClosestNode`).
    fn closest(&self, p: (f64, f64), skip: Option<usize>) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for (id, _) in self.leaves() {
            if Some(id) == skip {
                continue;
            }
            let d = self.n(id).tile.dist2(p);
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some((id, d));
            }
        }
        best.map(|(id, _)| id)
    }

    /// How a launched window lands with the user's settings
    /// (`use_active_for_splits` on, nothing focused there): it splits the
    /// leaf closest to the pointer.
    pub fn insert(&mut self, win: usize, cursor: (f64, f64)) {
        let pnode = self.alloc(Node {
            parent: None,
            kind: Kind::Leaf(win),
            tile: self.work,
        });
        let Some(opening) = self.closest(cursor, Some(pnode)) else {
            return;
        };
        let ob = self.n(opening).tile;
        let side_by_side = self.cfg.splits_side_by_side(&ob);
        let new_first = match self.cfg.force_split {
            1 => true,
            2 => false,
            _ => {
                if side_by_side {
                    cursor.0 < ob.x + ob.w / 2.0
                } else {
                    cursor.1 < ob.y + ob.h / 2.0
                }
            }
        };
        let ratio = self.cfg.default_split_ratio;
        self.wrap(opening, pnode, side_by_side, new_first, ratio);
    }

    /// Make `pnode` the sibling of `opening` (a leaf or a split).
    fn wrap(
        &mut self,
        opening: usize,
        pnode: usize,
        side_by_side: bool,
        new_first: bool,
        ratio: f64,
    ) {
        let ob = self.n(opening).tile;
        let ch = if new_first {
            [pnode, opening]
        } else {
            [opening, pnode]
        };
        let gp = self.n(opening).parent;
        let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
        let parent = self.alloc(Node {
            parent: gp,
            kind: Kind::Split {
                top: !side_by_side,
                ratio,
                ch,
            },
            tile: ob,
        });
        if let Some(gp) = gp {
            if let Kind::Split { ch, .. } = &mut self.nm(gp).kind {
                for c in ch.iter_mut() {
                    if *c == opening {
                        *c = parent;
                    }
                }
            }
        }
        self.nm(opening).parent = Some(parent);
        self.nm(pnode).parent = Some(parent);
        self.recalc();
    }

    /// Whether a split of this tile can be forced in the given direction
    /// with `split_width_multiplier` between 0.1 and 3.
    fn can_split(&self, tile: &Rect, side_by_side: bool) -> bool {
        if side_by_side {
            tile.w > tile.h * MULT_SIDE + ASPECT_MARGIN
        } else {
            tile.w < tile.h * MULT_STACK - ASPECT_MARGIN
        }
    }

    /// The oldest node (`getFirstNode`).
    fn first_node(&self) -> Option<usize> {
        self.order.first().copied()
    }

    /// The oldest leaf (`addTarget`'s fallback when nothing tiled is under
    /// the pointer).
    fn first_leaf(&self) -> Option<usize> {
        self.leaves().next().map(|(id, _)| id)
    }

    /// The leaf whose window is unambiguously under `p`.
    fn pointer_leaf(&self, p: (f64, f64)) -> Option<usize> {
        let hits: Vec<usize> = self
            .leaves()
            .filter(|(id, _)| self.n(*id).tile.inflate(self.cfg.grab).holds(p, 0.0))
            .map(|(id, _)| id)
            .collect();
        match hits[..] {
            [id] => {
                let r = window_rect(&self.n(id).tile, &self.work, &self.cfg);
                r.holds(p, POINTER_MARGIN).then_some(id)
            }
            _ => None,
        }
    }

    /// Where an un-floated window lands, or `None` if that cannot be told.
    fn opening(&self, place: Placement) -> Result<Option<usize>, ()> {
        if self.order.is_empty() {
            return Ok(None);
        }
        match place {
            Placement::FirstNode => Ok(self.first_node()),
            Placement::Visible { pointer, monitor } => {
                if !monitor.holds(pointer, -1.0) {
                    Ok(self.first_leaf())
                } else if !self.work.holds(pointer, 1.0) {
                    // On the bar or the outer gap: neither rule is certain.
                    Err(())
                } else if !self.covers.is_empty() {
                    Ok(self.first_leaf())
                } else {
                    self.pointer_leaf(pointer).map(Some).ok_or(())
                }
            }
        }
    }

    /// Un-float `win` with forced direction, side and ratio, landing where
    /// `place` says. False if the landing spot cannot be told or the
    /// direction cannot be forced there; the state is unchanged then.
    fn insert_placed(
        &mut self,
        win: usize,
        place: Placement,
        side_by_side: bool,
        new_first: bool,
        ratio: f64,
    ) -> bool {
        self.covers.retain(|&c| c != win);
        let Ok(opening) = self.opening(place) else {
            return false;
        };
        self.insert_at(win, opening, side_by_side, new_first, ratio)
    }

    fn insert_at(
        &mut self,
        win: usize,
        opening: Option<usize>,
        side_by_side: bool,
        new_first: bool,
        ratio: f64,
    ) -> bool {
        let Some(opening) = opening else {
            self.alloc(Node {
                parent: None,
                kind: Kind::Leaf(win),
                tile: self.work,
            });
            return true;
        };
        if !self.can_split(&self.n(opening).tile, side_by_side) {
            return false;
        }
        let pnode = self.alloc(Node {
            parent: None,
            kind: Kind::Leaf(win),
            tile: self.work,
        });
        self.wrap(opening, pnode, side_by_side, new_first, ratio);
        true
    }

    /// The same, ignoring whether the direction can be forced with the
    /// current tile shape (planning the structure; [`realize`] then makes
    /// the shapes work).
    fn insert_shape(
        &mut self,
        win: usize,
        opening: Option<usize>,
        side_by_side: bool,
        new_first: bool,
    ) -> bool {
        let Some(opening) = opening else {
            self.alloc(Node {
                parent: None,
                kind: Kind::Leaf(win),
                tile: self.work,
            });
            return true;
        };
        let pnode = self.alloc(Node {
            parent: None,
            kind: Kind::Leaf(win),
            tile: self.work,
        });
        self.wrap(opening, pnode, side_by_side, new_first, 1.0);
        true
    }

    /// `removeTarget`: the sibling takes the parent's place.
    pub fn remove(&mut self, win: usize) {
        let Some(id) = self.leaf(win) else { return };
        let Some(parent) = self.n(id).parent else {
            self.erase(id);
            return;
        };
        let Kind::Split { ch, .. } = self.n(parent).kind.clone() else {
            unreachable!()
        };
        let sibling = if ch[0] == id { ch[1] } else { ch[0] };
        let gp = self.n(parent).parent;
        self.nm(sibling).parent = gp;
        if let Some(gp) = gp {
            if let Kind::Split { ch, .. } = &mut self.nm(gp).kind {
                for c in ch.iter_mut() {
                    if *c == parent {
                        *c = sibling;
                    }
                }
            }
        }
        self.erase(parent);
        self.erase(id);
        self.recalc();
    }

    /// The nearest ancestor of `id` with the given orientation.
    fn nearest(&self, id: usize, top: bool) -> Option<usize> {
        let mut cur = self.n(id).parent;
        while let Some(p) = cur {
            if matches!(self.n(p).kind, Kind::Split { top: t, .. } if t == top) {
                return Some(p);
            }
            cur = self.n(p).parent;
        }
        None
    }

    /// `resizeTarget` with no corner (what `hl.dsp.window.resize` does).
    pub fn resize(&mut self, win: usize, dx: f64, dy: f64) {
        let Some(id) = self.leaf(win) else { return };
        for (top, d) in [(false, dx), (true, dy)] {
            if let Some(a) = self.nearest(id, top) {
                let len = if top {
                    self.n(a).tile.h
                } else {
                    self.n(a).tile.w
                };
                if let Kind::Split { ratio, .. } = &mut self.nm(a).kind {
                    *ratio = (*ratio + d * 2.0 / len).clamp(MIN_RATIO, MAX_RATIO);
                }
            }
        }
        self.recalc();
    }

    /// Run one op the way Hyprland would; false if its outcome cannot be
    /// told (see [`Sim::opening`]) or the direction cannot be forced.
    pub fn apply(&mut self, op: &Op, place: Placement) -> bool {
        match *op {
            Op::Float(w) => self.remove(w),
            Op::Cover(w) => self.covers.push(w),
            Op::Insert {
                win,
                side_by_side,
                new_first,
                ratio,
                near_pointer: false,
            } => {
                return self.insert_placed(win, place, side_by_side, new_first, ratio);
            }
            Op::Insert {
                win,
                side_by_side,
                new_first,
                ratio,
                near_pointer: true,
            } => {
                self.covers.retain(|&c| c != win);
                let Some(p) = self.pointer else { return false };
                let Some(opening) = self.closest(p, None) else {
                    return false;
                };
                if !safely_closest(self, opening, p) {
                    return false;
                }
                return self.insert_at(win, Some(opening), side_by_side, new_first, ratio);
            }
            Op::Resize { win, dx, dy } => self.resize(win, dx, dy),
        }
        true
    }

    fn recalc(&mut self) {
        let Some(root) = self.root() else { return };
        self.nm(root).tile = self.work;
        self.recalc_from(root);
    }

    fn recalc_from(&mut self, id: usize) {
        let tile = self.n(id).tile;
        let cfg = self.cfg;
        let Kind::Split { top, ratio, ch } = &mut self.nm(id).kind else {
            return;
        };
        if !cfg.preserve_split && !cfg.smart_split {
            *top = tile.h * cfg.split_width_multiplier > tile.w;
        }
        let (a, b) = split_box(&tile, !*top, *ratio);
        let ch = *ch;
        self.nm(ch[0]).tile = a;
        self.nm(ch[1]).tile = b;
        self.recalc_from(ch[0]);
        self.recalc_from(ch[1]);
    }

    /// A window whose resize moves split `id`: a leaf below it with no other
    /// split of the same orientation in between.
    fn handle(&self, id: usize) -> Option<usize> {
        let Kind::Split { top, .. } = self.n(id).kind else {
            return None;
        };
        self.leaves()
            .find(|&(leaf, _)| self.nearest(leaf, top) == Some(id))
            .map(|(_, w)| w)
    }

    fn ratio(&self, id: usize) -> f64 {
        match self.n(id).kind {
            Kind::Split { ratio, .. } => ratio,
            _ => 1.0,
        }
    }

    /// Set the ratio of split `id` with a resize. `None` if no window can
    /// reach it; `Some(None)` if it already has that ratio.
    fn set_ratio(&mut self, id: usize, ratio: f64) -> Option<Option<Op>> {
        let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
        let cur = self.ratio(id);
        if (cur - ratio).abs() < 1e-9 {
            return Some(None);
        }
        let win = self.handle(id)?;
        let Kind::Split { top, .. } = self.n(id).kind else {
            return None;
        };
        let len = if top {
            self.n(id).tile.h
        } else {
            self.n(id).tile.w
        };
        let d = (ratio - cur) * len / 2.0;
        let op = if top {
            Op::Resize {
                win,
                dx: 0.0,
                dy: d,
            }
        } else {
            Op::Resize {
                win,
                dx: d,
                dy: 0.0,
            }
        };
        self.resize(win, if top { 0.0 } else { d }, if top { d } else { 0.0 });
        Some(Some(op))
    }

    /// Window rectangles, per window.
    pub fn rects(&self) -> Vec<(usize, Rect)> {
        let mut out: Vec<(usize, Rect)> = self
            .leaves()
            .map(|(id, w)| (w, window_rect(&self.n(id).tile, &self.work, &self.cfg)))
            .collect();
        out.sort_by_key(|(w, _)| *w);
        out
    }

    fn shape_of(&self, id: usize) -> String {
        match self.n(id).kind {
            Kind::Leaf(w) => w.to_string(),
            Kind::Split { top, ch, .. } => {
                format!(
                    "({}{}{})",
                    self.shape_of(ch[0]),
                    if top { '/' } else { '|' },
                    self.shape_of(ch[1])
                )
            }
        }
    }

    fn shape(&self) -> String {
        self.root().map(|r| self.shape_of(r)).unwrap_or_default()
    }

    /// Shape plus node order: everything that decides future insertions.
    fn key(&self) -> String {
        let order: Vec<String> = self.order.iter().map(|&id| self.shape_of(id)).collect();
        format!("{}#{}", self.shape(), order.join(","))
    }
}

// ---- planning -----------------------------------------------------------

/// Canonical shape of a tree, ratios left out: `(a|b)` side by side,
/// `(a/b)` top/bottom.
fn shape_of_tree(t: &Tree) -> String {
    match t {
        Tree::Leaf(w) => w.to_string(),
        Tree::Split {
            side_by_side,
            first,
            second,
            ..
        } => {
            format!(
                "({}{}{})",
                shape_of_tree(first),
                if *side_by_side { '|' } else { '/' },
                shape_of_tree(second)
            )
        }
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub ops: Vec<Op>,
    /// Window rectangles once the plan has run, per window.
    pub expected: Vec<(usize, Rect)>,
    /// Whether `expected` is the target. A split whose ratio no resize can
    /// reach any more, or (without `preserve_split`) directions that dwindle
    /// will recompute, can leave it off.
    pub exact: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Move {
    Float(usize),
    /// `at`: on a visible workspace, the leaf (by window) the pointer must
    /// be over for the last insertion.
    Insert {
        win: usize,
        side_by_side: bool,
        new_first: bool,
        at: Option<usize>,
    },
    /// Insert next to `leaf` by the pointer rule, steering split ratios so
    /// that `leaf` is the one under the pointer (the fallback).
    Near {
        win: usize,
        side_by_side: bool,
        new_first: bool,
        leaf: usize,
    },
}

/// Plan the rebuild of a workspace into `target`, whose leaves are the
/// indices of its tiled windows, all of which are in the tree now.
/// `work` is the workspace's root tile.
///
/// On a workspace that is not shown the plan does not depend on the pointer,
/// except as a last resort: if no pointer-free way is found and `pointer` is
/// given (inside the work area), splits are made next to the leaf under the
/// pointer, with ratios steered to bring the right leaf there.
pub fn plan_rebuild(
    target: &Tree,
    work: Rect,
    cfg: &DwindleConfig,
    place: Placement,
    pointer: Option<(f64, f64)>,
) -> Result<Plan, String> {
    let wins = target.leaves();
    if wins.len() < 2 {
        return Ok(Plan {
            ops: Vec::new(),
            expected: layout_rects(target, work, cfg),
            exact: true,
        });
    }
    if let Placement::Visible { pointer, monitor } = place {
        if monitor.holds(pointer, -1.0) && !work.holds(pointer, 1.0) {
            return Err(
                "the pointer is on the bar or the screen edge of the workspace's monitor".into(),
            );
        }
    }
    let mut inexact = None;
    if place == Placement::FirstNode {
        for (anchor, path) in constructions(target) {
            match realize(target, work, cfg, place, anchor, &path, None) {
                Some(plan) if plan.exact => return Ok(plan),
                Some(plan) => inexact = inexact.or(Some(plan)),
                None => {}
            }
        }
    }
    if let Some(plan) = search(target, work, cfg, place) {
        if plan.exact {
            return Ok(plan);
        }
        inexact = inexact.or(Some(plan));
    }
    if let (Placement::FirstNode, Some(p)) = (place, pointer) {
        if work.holds(p, 1.0) {
            for (anchor, path) in pointer_paths(target) {
                match realize(target, work, cfg, place, anchor, &path, Some(p)) {
                    Some(plan) if plan.exact => return Ok(plan),
                    Some(plan) => inexact = inexact.or(Some(plan)),
                    None => {}
                }
            }
        }
    }
    if let Some(plan) = inexact {
        return Ok(plan);
    }
    Err(format!(
        "no way to build {} was found",
        shape_of_tree(target)
    ))
}

/// One step of a spine: the split's direction, the leaf beside the spine,
/// and whether that leaf is the split's first child.
type SpineStep = (bool, usize, bool);

/// Every way to see `t` as a spine (a caterpillar): a path from the root to
/// a bottom leaf where every split has a single leaf on the other side.
fn spines(t: &Tree) -> Vec<(Vec<SpineStep>, usize)> {
    match t {
        Tree::Leaf(w) => vec![(Vec::new(), *w)],
        Tree::Split {
            side_by_side,
            first,
            second,
            ..
        } => {
            let mut out = Vec::new();
            if let Tree::Leaf(s) = **second {
                for (mut sp, b) in spines(first) {
                    sp.insert(0, (*side_by_side, s, false));
                    out.push((sp, b));
                }
            }
            if let Tree::Leaf(f) = **first {
                for (mut sp, b) in spines(second) {
                    sp.insert(0, (*side_by_side, f, true));
                    out.push((sp, b));
                }
            }
            out
        }
    }
}

fn wraps(spine: &[SpineStep]) -> impl Iterator<Item = Move> + '_ {
    spine
        .iter()
        .map(|&(side_by_side, win, new_first)| Move::Insert {
            win,
            side_by_side,
            new_first,
            at: None,
        })
}

/// Direct pointer-free constructions, for a workspace that is not shown.
/// Every insertion wraps the oldest node, so:
///
/// - a caterpillar is built by starting from its bottom leaf and wrapping it
///   with the other leaves from the outside in;
/// - a split of two caterpillars `(X, Y)` by starting from a placeholder `p`
///   (a leaf of one side), giving it the other side's bottom leaf as
///   sibling, wrapping `p` with the leaves of its side, and taking `p` out:
///   the innermost leaf takes its place and the oldest node is now the other
///   side's bottom leaf, which is wrapped with its side's leaves, `p`
///   among them.
fn constructions(target: &Tree) -> Vec<(usize, Vec<Move>)> {
    let mut out = Vec::new();
    for (sp, b) in spines(target) {
        out.push((b, wraps(&sp).collect()));
    }
    let Tree::Split {
        side_by_side,
        first,
        second,
        ..
    } = target
    else {
        return out;
    };
    // (placeholder's side, other side, other side is first)
    for (own, other, other_first) in [(&**second, &**first, true), (&**first, &**second, false)] {
        for (sp_own, b_own) in spines(own) {
            for (sp_other, b_other) in spines(other) {
                for &(_, p, _) in &sp_other {
                    for temp_side in [true, false] {
                        let mut path = vec![Move::Insert {
                            win: b_other,
                            side_by_side: *side_by_side,
                            new_first: other_first,
                            at: None,
                        }];
                        path.extend(wraps(&sp_own));
                        path.push(Move::Insert {
                            win: b_own,
                            side_by_side: temp_side,
                            new_first: false,
                            at: None,
                        });
                        path.push(Move::Float(p));
                        path.extend(wraps(&sp_other));
                        out.push((p, path));
                    }
                }
            }
        }
    }
    // An outer spine of single leaves around a core split of two
    // caterpillars: build the core with two placeholders (`a`, then `r`,
    // one of the outer leaves), so that once both are taken out the oldest
    // node is the core's root, and wrap it with the outer leaves.
    let mut outer: Vec<SpineStep> = Vec::new();
    let mut core = target;
    while let Tree::Split {
        side_by_side,
        first,
        second,
        ..
    } = core
    {
        if !outer.is_empty() {
            push_outer_core(&mut out, &outer, core);
        }
        match (&**first, &**second) {
            (Tree::Leaf(f), other) if !matches!(other, Tree::Leaf(_)) => {
                outer.push((*side_by_side, *f, true));
                core = other;
            }
            (other, Tree::Leaf(s)) if !matches!(other, Tree::Leaf(_)) => {
                outer.push((*side_by_side, *s, false));
                core = other;
            }
            _ => break,
        }
    }
    out
}

fn push_outer_core(out: &mut Vec<(usize, Vec<Move>)>, outer: &[SpineStep], core: &Tree) {
    let Tree::Split {
        side_by_side,
        first,
        second,
        ..
    } = core
    else {
        return;
    };
    let outer_leaves: Vec<usize> = outer.iter().map(|&(_, w, _)| w).collect();
    for (own, other, other_first) in [(&**second, &**first, true), (&**first, &**second, false)] {
        for (sp_own, b_own) in spines(own) {
            for (sp_other, b_other) in spines(other) {
                for &r in &outer_leaves {
                    let a_choices = sp_other
                        .iter()
                        .map(|&(_, w, _)| w)
                        .chain(outer_leaves.iter().copied())
                        .filter(|&a| a != r);
                    for a in a_choices.collect::<Vec<_>>() {
                        let mut path = vec![Move::Insert {
                            win: r,
                            side_by_side: *side_by_side,
                            new_first: other_first,
                            at: None,
                        }];
                        path.extend(wraps(&sp_own));
                        path.push(Move::Insert {
                            win: b_own,
                            side_by_side: true,
                            new_first: false,
                            at: None,
                        });
                        path.push(Move::Float(a));
                        path.extend(wraps(&sp_other));
                        path.push(Move::Insert {
                            win: b_other,
                            side_by_side: true,
                            new_first: false,
                            at: None,
                        });
                        path.push(Move::Float(r));
                        path.extend(wraps(outer));
                        out.push((a, path));
                    }
                }
            }
        }
    }
}

/// The fallback: top-down, each split made next to the leaf that stands
/// for it, by the pointer rule. Several orders, since which split ratios a
/// window can still reach (to steer and put back) depends on it.
fn pointer_paths(target: &Tree) -> Vec<(usize, Vec<Move>)> {
    fn rep(t: &Tree) -> usize {
        match t {
            Tree::Leaf(w) => *w,
            Tree::Split { first, .. } => rep(first),
        }
    }
    let mut out = Vec::new();
    for (bfs, second_first) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut path = Vec::new();
        let mut todo = VecDeque::from([target]);
        while let Some(t) = if bfs {
            todo.pop_front()
        } else {
            todo.pop_back()
        } {
            if let Tree::Split {
                side_by_side,
                first,
                second,
                ..
            } = t
            {
                path.push(Move::Near {
                    win: rep(second),
                    side_by_side: *side_by_side,
                    new_first: false,
                    leaf: rep(first),
                });
                let (a, b) = if second_first != !bfs {
                    (&**second, &**first)
                } else {
                    (&**first, &**second)
                };
                todo.push_back(a);
                todo.push_back(b);
            }
        }
        out.push((rep(target), path));
    }
    out
}

/// Breadth-first search for a way to build `target`: moves are taking out
/// the oldest leaf or putting a floating window back (it lands by
/// `place`). Bounded in states and time; finds every tree of up to five
/// windows.
fn search(target: &Tree, work: Rect, cfg: &DwindleConfig, place: Placement) -> Option<Plan> {
    let wins = target.leaves();
    let goal = shape_of_tree(target);
    let plan_cfg = cfg.during_plan();

    struct State {
        sim: Sim,
        floating: Vec<usize>,
        parent: usize,
        mv: Option<Move>,
    }
    let mut states: Vec<State> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue = VecDeque::new();
    for &anchor in &wins {
        let mut sim = Sim::new(work, plan_cfg);
        sim.insert_at(anchor, None, true, false, 1.0);
        let floating: Vec<usize> = wins.iter().copied().filter(|&w| w != anchor).collect();
        seen.insert(format!("{}{:?}", sim.key(), floating));
        states.push(State {
            sim,
            floating,
            parent: usize::MAX,
            mv: None,
        });
        queue.push_back(states.len() - 1);
    }
    let deadline = std::time::Instant::now() + SEARCH_TIME;
    let mut goals = 0;
    while let Some(i) = queue.pop_front() {
        if states[i].floating.is_empty() && states[i].sim.shape() == goal {
            let mut path = Vec::new();
            let mut cur = i;
            while states[cur].parent != usize::MAX {
                path.push(states[cur].mv.unwrap());
                cur = states[cur].parent;
            }
            path.reverse();
            let anchor = states[cur].sim.leaves().next().map(|(_, w)| w).unwrap();
            if let Some(plan) = realize(target, work, cfg, place, anchor, &path, None) {
                return Some(plan);
            }
            goals += 1;
            if goals >= SEARCH_GOALS {
                break;
            }
            continue;
        }
        if states.len() > SEARCH_STATES || std::time::Instant::now() > deadline {
            break;
        }
        let mut next: Vec<(Sim, Vec<usize>, Move)> = Vec::new();
        {
            let st = &states[i];
            for &w in &st.floating {
                let rest: Vec<usize> = st.floating.iter().copied().filter(|&f| f != w).collect();
                // Where `w` would land; for the last insertion on a visible
                // workspace any leaf, which the pointer must then be over.
                let openings: Vec<(Option<usize>, Option<usize>)> = match place {
                    Placement::FirstNode => vec![(st.sim.first_node(), None)],
                    Placement::Visible { pointer, monitor } => {
                        if !monitor.holds(pointer, -1.0) || !rest.is_empty() {
                            vec![(st.sim.first_leaf(), None)]
                        } else {
                            st.sim
                                .leaves()
                                .map(|(id, lw)| (Some(id), Some(lw)))
                                .collect()
                        }
                    }
                };
                for (opening, at) in openings {
                    for (side_by_side, new_first) in
                        [(true, false), (false, false), (true, true), (false, true)]
                    {
                        let mut s = st.sim.clone();
                        if s.insert_shape(w, opening, side_by_side, new_first) {
                            next.push((
                                s,
                                rest.clone(),
                                Move::Insert {
                                    win: w,
                                    side_by_side,
                                    new_first,
                                    at,
                                },
                            ));
                        }
                    }
                }
            }
            let tiled: Vec<usize> = st.sim.leaves().map(|(_, w)| w).collect();
            if tiled.len() > 1 {
                // Only the oldest leaf: taking it out is what moves the
                // landing spot on (other floats were never needed in
                // practice and multiply the search).
                if let Some(w) = st.sim.first_leaf().map(|id| match st.sim.n(id).kind {
                    Kind::Leaf(w) => w,
                    _ => unreachable!(),
                }) {
                    let mut s = st.sim.clone();
                    s.remove(w);
                    let mut f = st.floating.clone();
                    f.push(w);
                    f.sort();
                    next.push((s, f, Move::Float(w)));
                }
            }
        }
        for (sim, floating, mv) in next {
            if seen.insert(format!("{}{:?}", sim.key(), floating)) {
                states.push(State {
                    sim,
                    floating,
                    parent: i,
                    mv: Some(mv),
                });
                queue.push_back(states.len() - 1);
            }
        }
    }
    None
}

/// Pair the nodes of a finished tree with the target's splits.
fn target_ratios(sim: &Sim, id: usize, t: &Tree, out: &mut HashMap<usize, f64>) {
    if let (
        Kind::Split { ch, .. },
        Tree::Split {
            ratio,
            first,
            second,
            ..
        },
    ) = (&sim.n(id).kind, t)
    {
        out.insert(id, *ratio);
        target_ratios(sim, ch[0], first, out);
        target_ratios(sim, ch[1], second, out);
    }
}

/// Turn a search path into ops, with the target ratios: given at creation
/// to the splits that survive (so that ones no resize can reach later are
/// right from the start), and set by resizes for the rest at the end. On a
/// visible workspace the last insertion may need ratios changed first to
/// bring its leaf under the pointer.
fn realize(
    target: &Tree,
    work: Rect,
    cfg: &DwindleConfig,
    place: Placement,
    anchor: usize,
    path: &[Move],
    pointer: Option<(f64, f64)>,
) -> Option<Plan> {
    let plan_cfg = cfg.during_plan();
    let visible = matches!(place, Placement::Visible { .. });
    let wins = target.leaves();

    // Pass 1: which node each insertion creates, and which survive.
    let mut sim = Sim::new(work, plan_cfg);
    sim.insert_at(anchor, None, true, false, 1.0);
    let mut created: Vec<usize> = Vec::new();
    for mv in path {
        match *mv {
            Move::Float(w) => sim.remove(w),
            Move::Insert {
                win,
                side_by_side,
                new_first,
                at,
            } => {
                let opening = match at {
                    Some(lw) => sim.leaf(lw),
                    None => match place {
                        Placement::FirstNode => sim.first_node(),
                        Placement::Visible { .. } => sim.first_leaf(),
                    },
                };
                created.push(sim.nodes.len() + 1);
                if !sim.insert_shape(win, opening, side_by_side, new_first) {
                    return None;
                }
            }
            Move::Near {
                win,
                side_by_side,
                new_first,
                leaf,
            } => {
                let opening = sim.leaf(leaf);
                created.push(sim.nodes.len() + 1);
                if !sim.insert_shape(win, opening, side_by_side, new_first) {
                    return None;
                }
            }
        }
    }
    let mut want: HashMap<usize, f64> = HashMap::new();
    target_ratios(&sim, sim.root()?, target, &mut want);

    // Pass 2: the real ops, checked against the rules.
    let mut sim = Sim::new(work, plan_cfg);
    sim.pointer = pointer;
    sim.insert_at(anchor, None, true, false, 1.0);
    let mut ops: Vec<Op> = Vec::new();
    for &w in wins.iter().filter(|&&w| w != anchor) {
        ops.push(Op::Float(w));
    }
    if visible {
        for &w in wins.iter().filter(|&&w| w != anchor) {
            ops.push(Op::Cover(w));
            sim.covers.push(w);
        }
    }
    let mut k = 0;
    for mv in path {
        match *mv {
            Move::Float(w) => {
                sim.remove(w);
                ops.push(Op::Float(w));
                if visible {
                    sim.covers.push(w);
                    ops.push(Op::Cover(w));
                }
            }
            Move::Insert {
                win,
                side_by_side,
                new_first,
                at,
            } => {
                let ratio = want.get(&created[k]).copied().unwrap_or(1.0);
                k += 1;
                let mut steered: Vec<(usize, f64)> = Vec::new();
                if let (Some(lw), Placement::Visible { pointer, .. }) = (at, place) {
                    let leaf = sim.leaf(lw)?;
                    if sim.pointer_leaf(pointer) != Some(leaf) {
                        let mut done = false;
                        for cand in steer_into(&sim, leaf, pointer) {
                            let mut s = sim.clone();
                            let mut o = Vec::new();
                            let mut ok = true;
                            for &(id, r) in &cand {
                                match s.set_ratio(id, r) {
                                    Some(op) => o.extend(op),
                                    None => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if ok && s.pointer_leaf(pointer) == Some(leaf) {
                                steered = cand.iter().map(|&(id, _)| (id, sim.ratio(id))).collect();
                                sim = s;
                                ops.extend(o);
                                done = true;
                                break;
                            }
                        }
                        if !done {
                            return None;
                        }
                    }
                }
                let before = sim.clone();
                let op = Op::Insert {
                    win,
                    side_by_side,
                    new_first,
                    ratio,
                    near_pointer: false,
                };
                if !sim.apply(&op, place) {
                    // The target ratio makes the tile the wrong shape; try
                    // the default and fix it by a resize at the end.
                    sim = before;
                    let op = Op::Insert {
                        win,
                        side_by_side,
                        new_first,
                        ratio,
                        near_pointer: false,
                    };
                    // The tile it lands in has the wrong shape for the
                    // direction (the layout around it is not final yet):
                    // stretch it with its ancestors' ratios first. The
                    // final pass sets every ratio to its target.
                    let opening = sim.opening(place).ok()??;
                    let mut stretch = Vec::new();
                    let mut child = opening;
                    while let Some(par) = sim.n(child).parent {
                        let Kind::Split { top, ch, .. } = sim.n(par).kind else {
                            unreachable!()
                        };
                        // Taller for a top/bottom split: grow along top
                        // splits, shrink along side-by-side ones; the
                        // other way round for side by side.
                        let grow = top != side_by_side;
                        let first = ch[0] == child;
                        stretch.push((par, if grow == first { MAX_RATIO } else { MIN_RATIO }));
                        child = par;
                    }
                    stretch.reverse();
                    let mut undo = Vec::new();
                    for (id, r) in stretch {
                        let was = sim.ratio(id);
                        if let Some(o) = sim.set_ratio(id, r) {
                            undo.push((id, was));
                            ops.extend(o);
                        }
                    }
                    if !sim.apply(&op, place) {
                        return None;
                    }
                    ops.push(op);
                    // Put them back while a window can still reach them.
                    for (id, was) in undo {
                        if let Some(o) = sim.set_ratio(id, was) {
                            ops.extend(o);
                        }
                    }
                } else {
                    ops.push(op);
                }
                for (id, r) in steered {
                    ops.extend(sim.set_ratio(id, r)?);
                }
            }
            Move::Near {
                win,
                side_by_side,
                new_first,
                leaf,
            } => {
                let ratio = want.get(&created[k]).copied().unwrap_or(1.0);
                k += 1;
                let p = pointer?;
                let id = sim.leaf(leaf)?;
                let mut cands = vec![Vec::new()];
                if !safely_closest(&sim, id, p) {
                    cands = steer_into(&sim, id, p);
                }
                // A candidate counts only if every steered split can be put
                // back after the insertion.
                let step = cands.into_iter().find_map(|cand| {
                    let mut s = sim.clone();
                    let mut o = Vec::new();
                    for &(n, r) in &cand {
                        o.extend(s.set_ratio(n, r)?);
                    }
                    if !safely_closest(&s, id, p) {
                        return None;
                    }
                    let op = Op::Insert {
                        win,
                        side_by_side,
                        new_first,
                        ratio,
                        near_pointer: true,
                    };
                    if !s.apply(&op, place) {
                        return None;
                    }
                    o.push(op);
                    for &(n, _) in &cand {
                        o.extend(s.set_ratio(n, sim.ratio(n))?);
                    }
                    Some((s, o))
                });
                let (s, o) = step?;
                sim = s;
                ops.extend(o);
            }
        }
    }
    if sim.shape() != shape_of_tree(target) {
        return None;
    }

    // Remaining ratios, top-down.
    let mut exact = true;
    fn fix(sim: &mut Sim, id: usize, t: &Tree, ops: &mut Vec<Op>, exact: &mut bool) {
        let Tree::Split {
            ratio,
            first,
            second,
            ..
        } = t
        else {
            return;
        };
        match sim.set_ratio(id, *ratio) {
            Some(op) => ops.extend(op),
            None => *exact = false,
        }
        let Kind::Split { ch, .. } = sim.n(id).kind else {
            return;
        };
        fix(sim, ch[0], first, ops, exact);
        fix(sim, ch[1], second, ops, exact);
    }
    let root = sim.root()?;
    fix(&mut sim, root, target, &mut ops, &mut exact);

    // Without preserve_split, dwindle recomputes every direction from the
    // tile's shape at the next layout pass.
    let mut after = sim.clone();
    after.cfg = *cfg;
    after.recalc();
    if after.shape() != sim.shape() {
        exact = false;
    }
    Some(Plan {
        ops,
        expected: after.rects(),
        exact,
    })
}

/// The leaf contains the pointer and every other leaf is clearly farther.
fn safely_closest(s: &Sim, leaf: usize, p: (f64, f64)) -> bool {
    let d = s.n(leaf).tile.dist2(p).sqrt();
    s.leaves()
        .all(|(id, _)| id == leaf || s.n(id).tile.dist2(p).sqrt() >= d + POINTER_MARGIN)
}

/// Ratio changes, fewest first, that put `p` inside `leaf`'s window.
fn steer_into(sim: &Sim, leaf: usize, p: (f64, f64)) -> Vec<Vec<(usize, f64)>> {
    const GRID: [f64; 19] = [
        0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8,
        1.9,
    ];
    // How deep inside the tile the pointer must be: gaps, border, grab area.
    let margin = sim.cfg.gaps_in + sim.cfg.border + sim.cfg.grab + POINTER_MARGIN;
    // Ancestors per axis, root first: (node, side of the leaf).
    let mut chain: [Vec<(usize, usize)>; 2] = [Vec::new(), Vec::new()];
    let mut child = leaf;
    while let Some(par) = sim.n(child).parent {
        let Kind::Split { top, ch, .. } = sim.n(par).kind else {
            unreachable!()
        };
        chain[top as usize].push((par, if ch[0] == child { 0 } else { 1 }));
        child = par;
    }
    for c in chain.iter_mut() {
        c.reverse();
    }
    type Assign = Vec<(usize, f64)>;
    #[allow(clippy::too_many_arguments)]
    fn walk(
        sim: &Sim,
        c: &[(usize, usize)],
        k: usize,
        lo: f64,
        hi: f64,
        p: f64,
        m: f64,
        assign: &mut Assign,
        out: &mut Vec<Assign>,
    ) {
        if lo > p - m || hi < p + m {
            return;
        }
        if k == c.len() {
            out.push(assign.clone());
            return;
        }
        let (node, side) = c[k];
        let cur = sim.ratio(node);
        let mut options = vec![cur];
        if sim.handle(node).is_some() {
            options.extend(GRID);
            for d in [2.0, 16.0, 64.0] {
                let cut = if side == 0 { p + m + d } else { p - m - d };
                options.push(2.0 * (cut - lo) / (hi - lo));
            }
        }
        for r in options {
            let r = r.clamp(MIN_RATIO, MAX_RATIO);
            let cut = lo + (hi - lo) / 2.0 * r;
            let (nlo, nhi) = if side == 0 { (lo, cut) } else { (cut, hi) };
            let changed = (r - cur).abs() > 1e-9;
            if changed {
                assign.push((node, r));
            }
            walk(sim, c, k + 1, nlo, nhi, p, m, assign, out);
            if changed {
                assign.pop();
            }
            if out.len() > 2000 {
                return;
            }
        }
    }
    let w = sim.work;
    let mut xs = Vec::new();
    walk(
        sim,
        &chain[0],
        0,
        w.x,
        w.right(),
        p.0,
        margin,
        &mut Vec::new(),
        &mut xs,
    );
    let mut ys = Vec::new();
    walk(
        sim,
        &chain[1],
        0,
        w.y,
        w.bottom(),
        p.1,
        margin,
        &mut Vec::new(),
        &mut ys,
    );
    xs.sort_by_key(|a| a.len());
    ys.sort_by_key(|a| a.len());
    let mut out: Vec<Assign> = Vec::new();
    for x in xs.iter().take(20) {
        for y in ys.iter().take(20) {
            let mut a = x.clone();
            a.extend(y.iter().copied());
            out.push(a);
        }
    }
    out.sort_by_key(|a| a.len());
    out
}

/// How the live windows compare with the target: `true` per window that is
/// within `tol` pixels on every edge.
pub fn matches(live: &[(usize, Rect)], want: &[(usize, Rect)], tol: f64) -> Vec<(usize, bool)> {
    want.iter()
        .map(|(w, r)| {
            (
                *w,
                live.iter().any(|(lw, lr)| lw == w && lr.close_to(r, tol)),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user's configuration (Omarchy): force_split 2, preserve_split,
    /// border 2, gaps_in 2, gaps_out 5.
    fn omarchy() -> DwindleConfig {
        DwindleConfig {
            force_split: 2,
            preserve_split: true,
            border: 2.0,
            gaps_in: 2.0,
            grab: 10.0,
            ..DwindleConfig::default()
        }
    }

    /// 2560x1440 with a 26px bar and gaps_out 5.
    fn work_2560() -> Rect {
        Rect::new(5.0, 31.0, 2550.0, 1404.0)
    }

    /// The FALLBACK monitor the live experiments ran on: 1920x1080, bar 26.
    fn work_1920() -> Rect {
        Rect::new(5.0, 31.0, 1910.0, 1044.0)
    }

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::from_hypr([x, y], [w, h])
    }

    fn assert_rects(got: &[(usize, Rect)], want: &[(usize, Rect)]) {
        for (w, m) in matches(got, want, 1.0) {
            assert!(
                m,
                "window {w}: got {:?}, want {:?}",
                got.iter().find(|g| g.0 == w),
                want.iter().find(|g| g.0 == w)
            );
        }
        assert_eq!(got.len(), want.len());
    }

    fn sbs(ratio: f64, a: Tree, b: Tree) -> Tree {
        Tree::Split {
            side_by_side: true,
            ratio,
            first: Box::new(a),
            second: Box::new(b),
        }
    }

    fn tb(ratio: f64, a: Tree, b: Tree) -> Tree {
        Tree::Split {
            side_by_side: false,
            ratio,
            first: Box::new(a),
            second: Box::new(b),
        }
    }

    fn leaf(w: usize) -> Tree {
        Tree::Leaf(w)
    }

    /// The layout from the bug report: (Claude over grok) | x.com.
    fn bug_saved() -> Vec<Rect> {
        vec![
            r(7, 33, 1269, 696),
            r(7, 737, 1269, 696),
            r(1284, 33, 1269, 1400),
        ]
    }

    #[test]
    fn infer_bug_layout() {
        let t = infer_tree(&bug_saved(), &omarchy()).unwrap();
        let Tree::Split {
            side_by_side: true,
            ratio,
            first,
            second,
        } = &t
        else {
            panic!("{t:?}")
        };
        assert!((ratio - 1.0).abs() < 0.01, "{ratio}");
        assert_eq!(**second, leaf(2));
        let Tree::Split {
            side_by_side: false,
            ratio,
            first: a,
            second: b,
        } = &**first
        else {
            panic!("{first:?}")
        };
        assert!((ratio - 1.0).abs() < 0.01);
        assert_eq!((&**a, &**b), (&leaf(0), &leaf(1)));
        // And laying it out again gives the saved rectangles.
        let want: Vec<(usize, Rect)> = bug_saved().into_iter().enumerate().collect();
        assert_rects(&layout_rects(&t, work_2560(), &omarchy()), &want);
        assert_eq!(work_area(&bug_saved(), &omarchy()), Some(work_2560()));
    }

    #[test]
    fn infer_grid_prefers_dwindle_axis() {
        let w = work_1920();
        let t = sbs(1.0, tb(1.0, leaf(0), leaf(1)), tb(1.0, leaf(2), leaf(3)));
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy())
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        assert_eq!(infer_tree(&rects, &omarchy()).unwrap(), t);
    }

    #[test]
    fn infer_three_columns_as_caterpillar() {
        let w = work_1920();
        let t = sbs(0.66, leaf(0), sbs(1.0, leaf(1), leaf(2)));
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy())
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let got = infer_tree(&rects, &omarchy()).unwrap();
        let Tree::Split { first, .. } = &got else {
            panic!()
        };
        assert_eq!(**first, leaf(0));
        assert_rects(
            &layout_rects(&got, w, &omarchy()),
            &layout_rects(&t, w, &omarchy()),
        );
    }

    #[test]
    fn infer_uneven_ratios() {
        let w = work_1920();
        let t = sbs(1.3, tb(0.6, leaf(0), leaf(1)), leaf(2));
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy())
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        let got = infer_tree(&rects, &omarchy()).unwrap();
        let Tree::Split { ratio, first, .. } = &got else {
            panic!()
        };
        assert!((ratio - 1.3).abs() < 0.002, "{ratio}");
        let Tree::Split { ratio, .. } = &**first else {
            panic!()
        };
        assert!((ratio - 0.6).abs() < 0.002, "{ratio}");
    }

    #[test]
    fn infer_rejects_overlap() {
        assert!(infer_tree(&[r(0, 0, 100, 100), r(50, 50, 100, 100)], &omarchy()).is_none());
        assert!(infer_tree(&[], &omarchy()).is_none());
    }

    #[test]
    fn prune_like_dwindle() {
        let t = sbs(1.0, tb(1.2, leaf(0), leaf(1)), leaf(2));
        assert_eq!(
            t.clone().prune(&|w| w != 2),
            Some(tb(1.2, leaf(0), leaf(1)))
        );
        assert_eq!(
            t.clone().prune(&|w| w != 0),
            Some(sbs(1.0, leaf(1), leaf(2)))
        );
        assert_eq!(t.prune(&|_| false), None);
    }

    /// The sequence run live on workspace 9 (FALLBACK, cursor 960,540), with
    /// the rectangles Hyprland reported after each step.
    #[test]
    fn sim_matches_live_experiment() {
        let c = (960.0, 540.0);
        let mut s = Sim::new(work_1920(), omarchy());
        s.insert(0, c);
        assert_rects(&s.rects(), &[(0, r(7, 33, 1906, 1040))]);
        s.insert(1, c);
        assert_rects(
            &s.rects(),
            &[(0, r(7, 33, 949, 1040)), (1, r(964, 33, 949, 1040))],
        );
        // The cursor is on the border: the tie goes to the older leaf.
        s.insert(2, c);
        assert_rects(
            &s.rects(),
            &[
                (0, r(7, 33, 949, 516)),
                (1, r(964, 33, 949, 1040)),
                (2, r(7, 557, 949, 516)),
            ],
        );
        s.remove(1);
        assert_rects(
            &s.rects(),
            &[(0, r(7, 33, 1906, 516)), (2, r(7, 557, 1906, 516))],
        );
        s.insert(1, c);
        assert_rects(
            &s.rects(),
            &[
                (0, r(7, 33, 949, 516)),
                (1, r(964, 33, 949, 516)),
                (2, r(7, 557, 1906, 516)),
            ],
        );
        s.resize(2, 0.0, -100.0);
        assert_rects(
            &s.rects(),
            &[
                (0, r(7, 33, 949, 416)),
                (1, r(964, 33, 949, 416)),
                (2, r(7, 457, 1906, 616)),
            ],
        );
        s.resize(0, 300.0, 0.0);
        assert_rects(
            &s.rects(),
            &[
                (0, r(7, 33, 1249, 416)),
                (1, r(1264, 33, 649, 416)),
                (2, r(7, 457, 1906, 616)),
            ],
        );
    }

    /// The bug: with x.com closed, the other two collapse to top/bottom and
    /// a relaunched x.com splits whichever of them the cursor is over.
    #[test]
    fn sim_reproduces_the_bug() {
        let mut s = Sim::new(work_2560(), omarchy());
        s.insert(0, (500.0, 300.0));
        s.insert(2, (500.0, 300.0));
        s.insert(1, (500.0, 300.0));
        let saved: Vec<(usize, Rect)> = bug_saved().into_iter().enumerate().collect();
        assert_rects(&s.rects(), &saved);
        s.remove(2);
        s.insert(2, (600.0, 1000.0));
        assert_rects(
            &s.rects(),
            &[
                (0, r(7, 33, 2546, 696)),
                (1, r(7, 737, 1269, 696)),
                (2, r(1284, 737, 1269, 696)),
            ],
        );
    }

    /// Run a plan against a workspace whose current tree is `live`, the way
    /// Hyprland would with the plan's option overrides, then restore the
    /// user's settings (one more layout pass) and return the rectangles.
    fn run(plan: &Plan, live: &Sim, place: Placement) -> Vec<(usize, Rect)> {
        run_at(plan, live, place, None)
    }

    fn run_at(
        plan: &Plan,
        live: &Sim,
        place: Placement,
        pointer: Option<(f64, f64)>,
    ) -> Vec<(usize, Rect)> {
        let mut s = live.clone();
        s.pointer = pointer;
        let user = s.cfg;
        s.cfg = user.during_plan();
        for op in &plan.ops {
            assert!(
                s.apply(op, place),
                "op {op:?} would land somewhere unpredictable"
            );
        }
        s.cfg = user;
        s.recalc();
        s.rects()
    }

    /// `n` windows inserted in index order with the pointer at `c`: a
    /// stand-in for whatever state the launch left behind.
    fn messy(work: Rect, n: usize, c: (f64, f64)) -> Sim {
        let mut s = Sim::new(work, omarchy());
        for w in 0..n {
            s.insert(w, c);
        }
        s
    }

    fn check(target: &Tree, work: Rect, place: Placement) -> Plan {
        check_at(target, work, place, None)
    }

    fn uses_pointer(plan: &Plan) -> bool {
        plan.ops.iter().any(|o| {
            matches!(
                o,
                Op::Insert {
                    near_pointer: true,
                    ..
                }
            )
        })
    }

    fn check_at(target: &Tree, work: Rect, place: Placement, pointer: Option<(f64, f64)>) -> Plan {
        let cfg = omarchy();
        let plan = plan_rebuild(target, work, &cfg, place, pointer)
            .unwrap_or_else(|e| panic!("{target:?} {place:?}: {e}"));
        assert!(plan.exact, "{target:?}");
        let want = layout_rects(target, work, &cfg);
        assert_rects(&plan.expected, &want);
        let n = target.leaves().len();
        for start in [
            (work.x + 10.0, work.y + 10.0),
            (work.right() - 10.0, work.bottom() - 10.0),
        ] {
            assert_rects(
                &run_at(&plan, &messy(work, n, start), place, pointer),
                &want,
            );
        }
        plan
    }

    /// The run on workspace 9 with the options overridden: float b and c,
    /// put c above a (ratio 0.8), then b right of a (ratio 1.2). The
    /// rectangles are what Hyprland reported.
    #[test]
    fn first_node_matches_live_experiment() {
        let live = messy(work_1920(), 3, (960.0, 540.0));
        let plan = Plan {
            ops: vec![
                Op::Float(1),
                Op::Float(2),
                Op::Insert {
                    win: 2,
                    side_by_side: false,
                    new_first: true,
                    ratio: 0.8,
                    near_pointer: false,
                },
                Op::Insert {
                    win: 1,
                    side_by_side: true,
                    new_first: false,
                    ratio: 1.2,
                    near_pointer: false,
                },
            ],
            expected: Vec::new(),
            exact: true,
        };
        assert_rects(
            &run(&plan, &live, Placement::FirstNode),
            &[
                (0, r(7, 453, 1140, 620)),
                (1, r(1155, 453, 758, 620)),
                (2, r(7, 33, 1906, 412)),
            ],
        );
    }

    /// Every tree shape with leaves `lo..hi` in order, both directions at
    /// every split, 50/50.
    fn all_trees(lo: usize, hi: usize) -> Vec<Tree> {
        if hi - lo == 1 {
            return vec![leaf(lo)];
        }
        let mut out = Vec::new();
        for m in lo + 1..hi {
            for a in all_trees(lo, m) {
                for b in all_trees(m, hi) {
                    out.push(sbs(1.0, a.clone(), b.clone()));
                    out.push(tb(1.0, a.clone(), b.clone()));
                }
            }
        }
        out
    }

    /// Whether dwindle could hold this tree at all with the options the
    /// plan can set: every split's tile must allow its direction.
    fn splittable(t: &Tree, tile: Rect) -> bool {
        match t {
            Tree::Leaf(_) => true,
            Tree::Split {
                side_by_side,
                ratio,
                first,
                second,
            } => {
                let ok = if *side_by_side {
                    tile.w > tile.h * MULT_SIDE + ASPECT_MARGIN
                } else {
                    tile.w < tile.h * MULT_STACK - ASPECT_MARGIN
                };
                let (a, b) = split_box(&tile, *side_by_side, *ratio);
                ok && splittable(first, a) && splittable(second, b)
            }
        }
    }

    /// On a workspace that is not shown, every tree of up to five windows
    /// is built from any starting state, almost always without the pointer.
    #[test]
    fn hidden_builds_every_tree_up_to_five() {
        let w = work_2560();
        let mut free = 0;
        let mut pointer = Vec::new();
        let mut skipped = Vec::new();
        for n in 2..=5 {
            for t in all_trees(0, n) {
                match plan_rebuild(&t, w, &omarchy(), Placement::FirstNode, None) {
                    Ok(p) if p.exact => {
                        check(&t, w, Placement::FirstNode);
                        free += 1;
                    }
                    _ if splittable(&t, w) => {
                        // The fallback, with the pointer in each quadrant.
                        for c in quadrants(w).into_iter().take(4) {
                            assert!(uses_pointer(&check_at(
                                &t,
                                w,
                                Placement::FirstNode,
                                Some(c)
                            )));
                        }
                        pointer.push(shape_of_tree(&t));
                    }
                    _ => skipped.push(shape_of_tree(&t)),
                }
            }
        }
        // 2+8+40+224 shapes. Skipped: ones dwindle cannot hold at all (a tile
        // more than three times wider than tall split into top and bottom).
        assert_eq!(free + pointer.len() + skipped.len(), 274);
        eprintln!("pointer-free {free}, need the pointer {pointer:?}, impossible {skipped:?}");
        assert!(
            free >= 261 && pointer.len() <= 2 && skipped.len() <= 11,
            "{free} {pointer:?} {skipped:?}"
        );
        // Every tree of up to four windows that dwindle can split that way,
        // caterpillars and grids among them, is pointer-free. The impossible
        // ones stack four or more full-width rows: a tile more than three
        // times wider than tall would have to be split top/bottom.
        assert!(
            pointer.iter().all(|s| s.matches(['|', '/']).count() == 4),
            "{pointer:?}"
        );
        assert!(
            skipped.iter().all(|s| s.matches('/').count() >= 3),
            "{skipped:?}"
        );
    }

    #[test]
    fn hidden_six_windows() {
        let w = work_2560();
        let caterpillar = sbs(
            1.0,
            leaf(0),
            tb(
                1.0,
                leaf(1),
                sbs(1.0, leaf(2), tb(1.0, leaf(3), sbs(1.0, leaf(4), leaf(5)))),
            ),
        );
        let grid_2x3 = tb(
            1.0,
            sbs(0.66, leaf(0), sbs(1.0, leaf(1), leaf(2))),
            sbs(0.66, leaf(3), sbs(1.0, leaf(4), leaf(5))),
        );
        for t in [caterpillar, grid_2x3] {
            let plan = check(&t, w, Placement::FirstNode);
            assert!(!uses_pointer(&plan));
        }
        // Three columns of two: three regions of several windows, which the
        // oldest-node rule cannot build; the pointer fallback does.
        let grid_3x2 = sbs(
            0.66,
            tb(1.0, leaf(0), leaf(1)),
            sbs(1.0, tb(1.0, leaf(2), leaf(3)), tb(1.0, leaf(4), leaf(5))),
        );
        assert!(plan_rebuild(&grid_3x2, w, &omarchy(), Placement::FirstNode, None).is_err());
        for c in quadrants(w).into_iter().take(4) {
            check_at(&grid_3x2, w, Placement::FirstNode, Some(c));
        }
    }

    #[test]
    fn hidden_uneven_ratios_and_grid() {
        let w = work_1920();
        check(
            &sbs(1.3, tb(0.6, leaf(0), leaf(1)), leaf(2)),
            w,
            Placement::FirstNode,
        );
        check(
            &sbs(1.0, tb(1.0, leaf(0), leaf(1)), tb(1.0, leaf(2), leaf(3))),
            w,
            Placement::FirstNode,
        );
        // A grid whose root ratio no resize can reach once it is built: it
        // must be given at creation.
        check(
            &sbs(0.7, sbs(1.4, leaf(0), leaf(1)), sbs(0.6, leaf(2), leaf(3))),
            w,
            Placement::FirstNode,
        );
    }

    fn quadrants(w: Rect) -> [(f64, f64); 5] {
        let (x, y) = (w.x + w.w * 0.25, w.y + w.h * 0.25);
        let (x2, y2) = (w.x + w.w * 0.75, w.y + w.h * 0.75);
        [(x, y), (x2, y), (x, y2), (x2, y2), (2400.0, 700.0)]
    }

    /// The user's case on 2560x1440: (Claude over grok) | x.com, saved
    /// geometry from the bug report, with x.com closed and relaunched.
    #[test]
    fn bug_case_2560_any_pointer() {
        let cfg = omarchy();
        let t = infer_tree(&bug_saved(), &cfg).unwrap();
        let want: Vec<(usize, Rect)> = bug_saved().into_iter().enumerate().collect();
        let monitor = Rect::new(0.0, 0.0, 2560.0, 1440.0);
        // What the launch left: x.com split grok.
        let mut live = Sim::new(work_2560(), cfg);
        for (w, p) in [
            (0, (500.0, 300.0)),
            (2, (500.0, 300.0)),
            (1, (500.0, 300.0)),
        ] {
            live.insert(w, p);
        }
        live.remove(2);
        live.insert(2, (600.0, 1000.0));
        // Hidden workspace: the pointer is not even an input.
        let plan = check(&t, work_2560(), Placement::FirstNode);
        assert_rects(&run(&plan, &live, Placement::FirstNode), &want);
        // On screen: the pointer decides the last insertion only.
        for pointer in quadrants(work_2560()) {
            let place = Placement::Visible { pointer, monitor };
            let plan = check(&t, work_2560(), place);
            assert_rects(&run(&plan, &live, place), &want);
        }
    }

    #[test]
    fn visible_trees_any_pointer() {
        let w = work_1920();
        let monitor = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let trees = [
            sbs(1.0, leaf(0), leaf(1)),
            sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2))),
            sbs(1.0, leaf(0), tb(1.0, leaf(1), sbs(1.0, leaf(2), leaf(3)))),
            sbs(1.0, tb(1.0, leaf(0), leaf(1)), tb(1.0, leaf(2), leaf(3))),
            sbs(1.3, tb(0.6, leaf(0), leaf(1)), leaf(2)),
        ];
        for t in &trees {
            for fx in [0.1, 0.3, 0.5, 0.7, 0.9] {
                for fy in [0.1, 0.5, 0.9] {
                    let pointer = (w.x + w.w * fx, w.y + w.h * fy);
                    check(t, w, Placement::Visible { pointer, monitor });
                }
            }
            // Pointer on another monitor: the first-leaf rule throughout.
            check(
                t,
                w,
                Placement::Visible {
                    pointer: (3000.0, 500.0),
                    monitor,
                },
            );
        }
    }

    #[test]
    fn visible_refuses_pointer_on_the_bar() {
        let monitor = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let t = sbs(1.0, leaf(0), leaf(1));
        let e = plan_rebuild(
            &t,
            work_1920(),
            &omarchy(),
            Placement::Visible {
                pointer: (900.0, 10.0),
                monitor,
            },
            None,
        )
        .unwrap_err();
        assert!(e.contains("bar"), "{e}");
    }

    #[test]
    fn plan_single_window_needs_nothing() {
        let plan = plan_rebuild(
            &leaf(0),
            work_1920(),
            &omarchy(),
            Placement::FirstNode,
            None,
        )
        .unwrap();
        assert!(plan.ops.is_empty());
    }

    #[test]
    fn plan_floats_only_what_it_puts_back() {
        let t = sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2)));
        let plan = check(&t, work_1920(), Placement::FirstNode);
        let mut floats: Vec<usize> = plan
            .ops
            .iter()
            .filter_map(|o| if let Op::Float(w) = o { Some(*w) } else { None })
            .collect();
        let mut inserts: Vec<usize> = plan
            .ops
            .iter()
            .filter_map(|o| {
                if let Op::Insert { win, .. } = o {
                    Some(*win)
                } else {
                    None
                }
            })
            .collect();
        floats.sort();
        inserts.sort();
        assert_eq!(floats, inserts);
    }

    /// Without preserve_split the directions are recomputed from the tile
    /// shapes after the plan; a layout dwindle could never hold that way is
    /// planned, but flagged as not exact.
    #[test]
    fn without_preserve_split_inconsistent_shapes_are_flagged() {
        let cfg = DwindleConfig {
            preserve_split: false,
            ..omarchy()
        };
        let w = work_2560();
        let ok = sbs(1.0, tb(1.0, leaf(0), leaf(1)), leaf(2));
        assert!(
            plan_rebuild(&ok, w, &cfg, Placement::FirstNode, None)
                .unwrap()
                .exact
        );
        let odd = tb(1.0, leaf(0), leaf(1));
        assert!(
            !plan_rebuild(&odd, w, &cfg, Placement::FirstNode, None)
                .unwrap()
                .exact
        );
    }
}
