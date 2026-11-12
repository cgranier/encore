//! Put the tiled windows of a dwindle workspace back where they were saved.
//!
//! Restore launches windows with a `workspace N silent` rule and Hyprland's
//! dwindle layout inserts each one wherever a new window goes, so the
//! workspace ends up with the right windows in the wrong tree. This module
//! plans how to rebuild the tree; `hypr::run_tiling` runs the plan. Nothing
//! here talks to Hyprland, so all of it is tested without one.
//!
//! What the plan rests on (Hyprland 0.56.2,
//! `src/layout/algorithm/tiled/dwindle/DwindleAlgorithm.cpp`):
//!
//! - Inserting a window into a workspace that is not shown (`addTarget`, with
//!   the default `dwindle:use_active_for_splits = true`) splits the leaf
//!   closest to the *cursor*; ties go to the leaf that entered the tree
//!   first. The new window becomes the second child with `force_split = 2`,
//!   the first with `1`, and with `0` the side of the cursor decides. The
//!   split is side by side when the leaf is wider than tall
//!   (`w > h * split_width_multiplier`), and with `preserve_split` it stays
//!   that way afterwards.
//! - Only leaves are ever split. A window can never be inserted above an
//!   existing split, so restoring one window into an intact workspace can
//!   need the others to be taken out and put back.
//! - Floating a tiled window (`hl.dsp.window.float`) takes it out of the tree
//!   (its sibling takes the parent's place); un-floating it inserts it again
//!   by the rule above. Both act on the window's own workspace and neither
//!   moves focus or the cursor.
//! - Resizing a tiled window (`hl.dsp.window.resize`, relative) moves the
//!   split of its nearest side-by-side ancestor by `dx` pixels and that of
//!   its nearest top/bottom ancestor by `dy`, on the window's own workspace.
//! - `layoutmsg` (togglesplit, swapsplit, splitratio, ...) always goes to the
//!   focused monitor's active workspace, and `window.swap` and moving a
//!   window in a direction warp the cursor, so none of them is used.
//!
//! The plan therefore floats every window but one, then un-floats them one
//! by one so that each lands next to the right leaf, adjusting split ratios
//! with resizes before an insertion (to bring the right leaf under the
//! cursor, or to give it the right shape) and after it (to the saved ratio).
//! Everything is simulated first, with the same rules, and a plan is only
//! returned if the simulation reaches the target.

use std::collections::HashMap;

/// Ratios outside this range are clamped by dwindle.
pub const MIN_RATIO: f64 = 0.1;
pub const MAX_RATIO: f64 = 1.9;
/// How far inside its leaf the cursor must be before a leaf is trusted to
/// receive the next window. `hyprctl cursorpos` rounds down, and a cursor
/// exactly on a border is equally close to both sides.
const CURSOR_MARGIN: f64 = 4.0;
/// How clearly a leaf must be wide or tall to be sure of the split direction.
const ASPECT_MARGIN: f64 = 4.0;
/// Edge-to-edge distance under which two rectangles count as touching.
const EDGE_TOLERANCE: f64 = 3.0;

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

    fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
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
        let r = rects.iter().map(|r| r.right()).fold(f64::NEG_INFINITY, f64::max);
        let b = rects.iter().map(|r| r.bottom()).fold(f64::NEG_INFINITY, f64::max);
        Rect::new(x, y, r - x, b - y)
    }
}

/// The dwindle settings that decide where a window goes.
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
        }
    }
}

impl DwindleConfig {
    /// Whether a tile of this size gets a side-by-side split when a window
    /// is inserted into it.
    fn splits_side_by_side(&self, b: &Rect) -> bool {
        b.w > b.h * self.split_width_multiplier
    }

    /// Which child of a new split the old leaf stays in, when it is fixed.
    fn old_leaf_side(&self) -> usize {
        if self.force_split == 1 { 1 } else { 0 }
    }
}

/// A dwindle tree. Leaves carry window indices chosen by the caller.
/// `ratio` is dwindle's split ratio: the first child gets `ratio / 2` of the
/// parent's width (side by side) or height (top/bottom).
#[derive(Debug, Clone, PartialEq)]
pub enum Tree {
    Leaf(usize),
    Split { side_by_side: bool, ratio: f64, first: Box<Tree>, second: Box<Tree> },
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
            Tree::Split { side_by_side, ratio, first, second } => {
                match (first.prune(keep), second.prune(keep)) {
                    (Some(a), Some(b)) => Some(Tree::Split { side_by_side, ratio, first: Box::new(a), second: Box::new(b) }),
                    (Some(a), None) => Some(a),
                    (None, b) => b,
                }
            }
        }
    }

    /// Renumber the leaves.
    pub fn map_leaves(self, f: &dyn Fn(usize) -> usize) -> Tree {
        match self {
            Tree::Leaf(w) => Tree::Leaf(f(w)),
            Tree::Split { side_by_side, ratio, first, second } => Tree::Split {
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
        (Rect::new(b.x, b.y, first, b.h), Rect::new(b.x + first, b.y, b.w - first, b.h))
    } else {
        let first = b.h / 2.0 * ratio;
        (Rect::new(b.x, b.y, b.w, first), Rect::new(b.x, b.y + first, b.w, b.h - first))
    }
}

/// The window rectangle (`at`/`size`) of a tile: the border all round, plus
/// `gaps_in` on every edge that is not on the edge of the work area.
fn window_rect(tile: &Rect, work: &Rect, cfg: &DwindleConfig) -> Rect {
    let inner = |a: f64, b: f64| if (a - b).abs() > 0.5 { cfg.gaps_in } else { 0.0 };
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
    let axes = if prefer_side { [true, false] } else { [false, true] };
    for side_by_side in axes {
        let lo = |r: &Rect| if side_by_side { r.x } else { r.y };
        let hi = |r: &Rect| if side_by_side { r.right() } else { r.bottom() };
        let mut cuts: Vec<f64> = ids.iter().map(|&i| hi(&rects[i])).collect();
        cuts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        cuts.dedup_by(|a, b| (*a - *b).abs() <= EDGE_TOLERANCE);
        for cut in cuts {
            let (a, b): (Vec<usize>, Vec<usize>) = ids.iter().partition(|&&i| hi(&rects[i]) <= cut + EDGE_TOLERANCE);
            if a.is_empty() || b.is_empty() || b.iter().any(|&i| lo(&rects[i]) < cut - EDGE_TOLERANCE) {
                continue;
            }
            let end_a = a.iter().map(|&i| hi(&rects[i])).fold(f64::NEG_INFINITY, f64::max);
            let start_b = b.iter().map(|&i| lo(&rects[i])).fold(f64::INFINITY, f64::min);
            let mid = (end_a + start_b) / 2.0;
            let (start, len) = if side_by_side { (tile.x, tile.w) } else { (tile.y, tile.h) };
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
            Tree::Split { side_by_side, ratio, first, second } => {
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
    Split { top: bool, ratio: f64, ch: [usize; 2] },
}

#[derive(Debug, Clone)]
struct Node {
    parent: Option<usize>,
    kind: Kind,
    tile: Rect,
}

/// A model of one workspace's `CDwindleAlgorithm`: the nodes in the order of
/// `m_dwindleNodesData` (which breaks ties between equally close leaves) and
/// the insert, remove and resize rules for a workspace that is not shown.
#[derive(Debug, Clone)]
pub struct Sim {
    nodes: Vec<Option<Node>>,
    order: Vec<usize>,
    work: Rect,
    cfg: DwindleConfig,
}

/// One step of a plan, on window indices.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Take the window out of the tree.
    Float(usize),
    /// Put it back; it splits the leaf closest to the cursor.
    Unfloat(usize),
    /// Move the window's nearest side-by-side split by `dx` and its nearest
    /// top/bottom split by `dy`.
    Resize { win: usize, dx: f64, dy: f64 },
}

impl Sim {
    pub fn new(work: Rect, cfg: DwindleConfig) -> Self {
        Self { nodes: Vec::new(), order: Vec::new(), work, cfg }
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
        self.order.iter().copied().find(|&id| self.n(id).parent.is_none())
    }

    fn leaf(&self, win: usize) -> Option<usize> {
        self.order.iter().copied().find(|&id| matches!(self.n(id).kind, Kind::Leaf(w) if w == win))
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

    /// `addTarget` for a workspace that is not the focused monitor's active
    /// one (or has no focused tiled window): split the leaf closest to the
    /// cursor.
    pub fn insert(&mut self, win: usize, cursor: (f64, f64)) {
        let work = self.work;
        let pnode = self.alloc(Node { parent: None, kind: Kind::Leaf(win), tile: work });
        let Some(opening) = self.closest(cursor, Some(pnode)) else {
            return;
        };
        let ob = self.n(opening).tile;
        let side_by_side = self.cfg.splits_side_by_side(&ob);
        let new_first = match self.cfg.force_split {
            1 => true,
            2 => false,
            _ => {
                if side_by_side { cursor.0 < ob.x + ob.w / 2.0 } else { cursor.1 < ob.y + ob.h / 2.0 }
            }
        };
        let ch = if new_first { [pnode, opening] } else { [opening, pnode] };
        let gp = self.n(opening).parent;
        let ratio = self.cfg.default_split_ratio.clamp(MIN_RATIO, MAX_RATIO);
        let parent = self.alloc(Node { parent: gp, kind: Kind::Split { top: !side_by_side, ratio, ch }, tile: ob });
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

    /// `removeTarget`: the sibling takes the parent's place.
    pub fn remove(&mut self, win: usize) {
        let Some(id) = self.leaf(win) else { return };
        let Some(parent) = self.n(id).parent else {
            self.erase(id);
            return;
        };
        let Kind::Split { ch, .. } = self.n(parent).kind.clone() else { unreachable!() };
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
                let len = if top { self.n(a).tile.h } else { self.n(a).tile.w };
                if let Kind::Split { ratio, .. } = &mut self.nm(a).kind {
                    *ratio = (*ratio + d * 2.0 / len).clamp(MIN_RATIO, MAX_RATIO);
                }
            }
        }
        self.recalc();
    }

    pub fn apply(&mut self, op: &Op, cursor: (f64, f64)) {
        match *op {
            Op::Float(w) => self.remove(w),
            Op::Unfloat(w) => self.insert(w, cursor),
            Op::Resize { win, dx, dy } => self.resize(win, dx, dy),
        }
    }

    fn recalc(&mut self) {
        let Some(root) = self.root() else { return };
        self.nm(root).tile = self.work;
        self.recalc_from(root);
    }

    fn recalc_from(&mut self, id: usize) {
        let tile = self.n(id).tile;
        let cfg = self.cfg;
        let Kind::Split { top, ratio, ch } = &mut self.nm(id).kind else { return };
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
        let Kind::Split { top, .. } = self.n(id).kind else { return None };
        self.leaves().find(|&(leaf, _)| self.nearest(leaf, top) == Some(id)).map(|(_, w)| w)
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
        let Kind::Split { top, .. } = self.n(id).kind else { return None };
        let len = if top { self.n(id).tile.h } else { self.n(id).tile.w };
        let d = (ratio - cur) * len / 2.0;
        let op = if top { Op::Resize { win, dx: 0.0, dy: d } } else { Op::Resize { win, dx: d, dy: 0.0 } };
        self.apply(&op, (0.0, 0.0));
        Some(Some(op))
    }

    /// Window rectangles, per window.
    pub fn rects(&self) -> Vec<(usize, Rect)> {
        let mut out: Vec<(usize, Rect)> =
            self.leaves().map(|(id, w)| (w, window_rect(&self.n(id).tile, &self.work, &self.cfg))).collect();
        out.sort_by_key(|(w, _)| *w);
        out
    }
}

// ---- planning -----------------------------------------------------------

#[derive(Debug, Clone)]
enum TKind {
    Leaf(usize),
    Split { side_by_side: bool, ratio: f64, ch: [usize; 2] },
}

fn flatten(tree: &Tree, out: &mut Vec<TKind>) -> usize {
    let id = out.len();
    out.push(TKind::Leaf(0));
    out[id] = match tree {
        Tree::Leaf(w) => TKind::Leaf(*w),
        Tree::Split { side_by_side, ratio, first, second } => {
            let a = flatten(first, out);
            let b = flatten(second, out);
            TKind::Split { side_by_side: *side_by_side, ratio: *ratio, ch: [a, b] }
        }
    };
    id
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub ops: Vec<Op>,
    /// Window rectangles once the plan has run, per window.
    pub expected: Vec<(usize, Rect)>,
    /// Insertions that needed split ratios changed first (direct build), or
    /// windows taken out of the tree (detour found by search).
    pub steered: usize,
    /// Whether `expected` is the target. A detour can leave a split whose
    /// ratio no resize can reach any more.
    pub exact: bool,
}

/// Plan the rebuild of a workspace into `target`, whose leaves are the
/// indices of its tiled windows, all of which are in the tree now.
///
/// `work` is the workspace's root tile and `cursor` where the pointer is;
/// the plan is only valid while the pointer stays there, so the caller
/// checks it again when it runs the plan.
pub fn plan_rebuild(target: &Tree, work: Rect, cursor: (f64, f64), cfg: &DwindleConfig) -> Result<Plan, String> {
    if cfg.smart_split {
        return Err("dwindle:smart_split is on; window placement then follows the cursor in ways not modelled".into());
    }
    if !cfg.use_active_for_splits {
        return Err("dwindle:use_active_for_splits is off; not modelled".into());
    }
    plan_direct(target, work, cursor, cfg).or_else(|e| search(target, work, cursor, cfg, SEARCH_STATES).ok_or(e))
}

/// Build the target top-down: every split is made by inserting the first
/// window of its new side next to the leaf that stands for it, with ratio
/// changes around the insertion when the cursor or the shape require them.
fn plan_direct(target: &Tree, work: Rect, cursor: (f64, f64), cfg: &DwindleConfig) -> Result<Plan, String> {
    let mut t = Vec::new();
    flatten(target, &mut t);
    let keep = cfg.old_leaf_side();
    let rep = |mut id: usize| loop {
        match &t[id] {
            TKind::Leaf(w) => return *w,
            TKind::Split { ch, .. } => id = ch[keep],
        }
    };

    let anchor = rep(0);
    let mut ops: Vec<Op> = target.leaves().into_iter().filter(|&w| w != anchor).map(Op::Float).collect();
    let mut sim = Sim::new(work, *cfg);
    sim.insert(anchor, cursor);

    // Final ratio of every split created so far, by sim node.
    let mut final_ratio: HashMap<usize, f64> = HashMap::new();
    let mut frontier: Vec<usize> = if matches!(t[0], TKind::Split { .. }) { vec![0] } else { vec![] };
    let mut steered = 0;

    while !frontier.is_empty() {
        let mut chosen = None;
        'search: for pass in 0..2 {
            for (i, &tn) in frontier.iter().enumerate() {
                let TKind::Split { side_by_side, ratio, ch } = t[tn] else { unreachable!() };
                let step = Step { old: rep(tn), new: rep(ch[1 - keep]), side_by_side, ratio: Some(ratio), keep };
                let candidates = if pass == 0 { vec![Vec::new()] } else { steer_candidates(&sim, &step, cursor) };
                for steer in candidates {
                    if let Some(done) = try_step(&sim, &step, &steer, &final_ratio, cursor) {
                        chosen = Some((i, done, !steer.is_empty()));
                        break 'search;
                    }
                }
            }
        }
        let Some((i, (next, step_ops, created), was_steered)) = chosen else {
            let ws: Vec<String> = frontier
                .iter()
                .map(|&tn| match t[tn] {
                    TKind::Split { side_by_side, .. } => format!("{} next to window {}", if side_by_side { "side by side" } else { "above/below" }, rep(tn)),
                    _ => String::new(),
                })
                .collect();
            return Err(format!(
                "with the pointer at {:.0},{:.0} no window can be put {}",
                cursor.0,
                cursor.1,
                ws.join(" or ")
            ));
        };
        let tn = frontier.remove(i);
        let TKind::Split { ratio, ch, .. } = t[tn] else { unreachable!() };
        final_ratio.insert(created, ratio);
        sim = next;
        ops.extend(step_ops);
        steered += was_steered as usize;
        for c in ch {
            if matches!(t[c], TKind::Split { .. }) {
                frontier.push(c);
            }
        }
    }
    Ok(Plan { ops, expected: sim.rects(), steered, exact: true })
}

/// State budget for [`search`]: enough for every tree of up to five windows.
const SEARCH_STATES: usize = 40_000;
/// Time budget for [`search`].
const SEARCH_TIME: std::time::Duration = std::time::Duration::from_secs(3);
/// Ratio changes tried per move in [`search`], cheapest first.
const SEARCH_STEERS: usize = 6;

/// Canonical shape of a tree, ratios left out: `(a|b)` side by side,
/// `(a/b)` top/bottom.
fn shape_of_tree(t: &Tree) -> String {
    match t {
        Tree::Leaf(w) => w.to_string(),
        Tree::Split { side_by_side, first, second, .. } => {
            format!("({}{}{})", shape_of_tree(first), if *side_by_side { '|' } else { '/' }, shape_of_tree(second))
        }
    }
}

impl Sim {
    fn shape(&self) -> String {
        fn walk(s: &Sim, id: usize) -> String {
            match s.n(id).kind {
                Kind::Leaf(w) => w.to_string(),
                Kind::Split { top, ch, .. } => format!("({}{}{})", walk(s, ch[0]), if top { '/' } else { '|' }, walk(s, ch[1])),
            }
        }
        self.root().map(|r| walk(self, r)).unwrap_or_default()
    }
}

/// When the direct build is impossible (the cursor is on the wrong side of
/// a split that needs a tall or wide leaf), look for a detour: breadth-first
/// over states (tree shape plus the windows still floating), where a move
/// floats a tiled window or inserts a floating one next to any leaf, in
/// either direction. Windows can thus be parked in a temporary place that
/// gives another leaf the shape it needs, then taken out again. Ratios are
/// kept at their defaults along the way and set at the end.
fn search(target: &Tree, work: Rect, cursor: (f64, f64), cfg: &DwindleConfig, budget: usize) -> Option<Plan> {
    use std::collections::{HashSet, VecDeque};
    struct State {
        sim: Sim,
        floating: Vec<usize>,
        parent: Option<usize>,
        ops: Vec<Op>,
    }
    let goal = shape_of_tree(target);
    let wins = target.leaves();
    let keep = cfg.old_leaf_side();
    let mut states: Vec<State> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue = VecDeque::new();
    let deadline = std::time::Instant::now() + SEARCH_TIME;
    for &anchor in &wins {
        let mut sim = Sim::new(work, *cfg);
        sim.insert(anchor, cursor);
        let floating: Vec<usize> = wins.iter().copied().filter(|&w| w != anchor).collect();
        seen.insert(format!("{}{:?}", sim.shape(), floating));
        let ops = floating.iter().copied().map(Op::Float).collect();
        states.push(State { sim, floating, parent: None, ops });
        queue.push_back(states.len() - 1);
    }
    while let Some(i) = queue.pop_front() {
        if states[i].floating.is_empty() && states[i].sim.shape() == goal {
            return finish(target, &states.iter().map(|s| (s.parent, s.ops.clone())).collect::<Vec<_>>(), i, states[i].sim.clone());
        }
        if states.len() > budget || std::time::Instant::now() > deadline {
            return None;
        }
        let mut next: Vec<(Sim, Vec<usize>, Vec<Op>)> = Vec::new();
        let sim = &states[i].sim;
        for &w in &states[i].floating {
            let rest: Vec<usize> = states[i].floating.iter().copied().filter(|&f| f != w).collect();
            let leaves: Vec<usize> = sim.leaves().map(|(_, lw)| lw).collect();
            for &old in &leaves {
                for side_by_side in [true, false] {
                    let step = Step { old, new: w, side_by_side, ratio: None, keep };
                    let mut cands = vec![Vec::new()];
                    cands.extend(steer_candidates(sim, &step, cursor).into_iter().take(SEARCH_STEERS));
                    for steer in cands {
                        let back: HashMap<usize, f64> = steer.iter().map(|&(id, _)| (id, sim.ratio(id))).collect();
                        if let Some((s, ops, _)) = try_step(sim, &step, &steer, &back, cursor) {
                            next.push((s, rest.clone(), ops));
                            break;
                        }
                    }
                }
            }
        }
        let tiled: Vec<usize> = sim.leaves().map(|(_, w)| w).collect();
        if tiled.len() > 1 {
            for &w in &tiled {
                let mut s = sim.clone();
                s.remove(w);
                let mut f = states[i].floating.clone();
                f.push(w);
                f.sort();
                next.push((s, f, vec![Op::Float(w)]));
            }
        }
        for (s, f, ops) in next {
            if seen.insert(format!("{}{:?}", s.shape(), f)) {
                states.push(State { sim: s, floating: f, parent: Some(i), ops });
                queue.push_back(states.len() - 1);
            }
        }
    }
    None
}

/// Collect the ops along a search path and set the target ratios top-down.
fn finish(target: &Tree, path: &[(Option<usize>, Vec<Op>)], end: usize, mut sim: Sim) -> Option<Plan> {
    let mut chain = Vec::new();
    let mut cur = Some(end);
    while let Some(i) = cur {
        chain.push(i);
        cur = path[i].0;
    }
    let mut ops: Vec<Op> = chain.iter().rev().flat_map(|&i| path[i].1.clone()).collect();
    let mut exact = true;
    fn walk(t: &Tree, id: usize, sim: &mut Sim, ops: &mut Vec<Op>, exact: &mut bool) {
        let Tree::Split { ratio, first, second, .. } = t else { return };
        match sim.set_ratio(id, *ratio) {
            Some(op) => ops.extend(op),
            None => *exact = false,
        }
        let Kind::Split { ch, .. } = sim.n(id).kind else { return };
        walk(first, ch[0], sim, ops, exact);
        walk(second, ch[1], sim, ops, exact);
    }
    let root = sim.root()?;
    walk(target, root, &mut sim, &mut ops, &mut exact);
    let steered = ops.iter().filter(|o| matches!(o, Op::Float(_))).count();
    Some(Plan { ops, expected: sim.rects(), steered, exact })
}

struct Step {
    /// The leaf that stands for the split's subtree so far.
    old: usize,
    /// The window to insert next to it.
    new: usize,
    side_by_side: bool,
    /// The new split's ratio, or `None` to leave dwindle's default.
    ratio: Option<f64>,
    keep: usize,
}

/// Steer the given splits to the given ratios, insert `step.new`, check it
/// landed where planned, give the new split its ratio and set the steered
/// splits to their ratio in `restore`. Returns the new state, the ops and the
/// new split's node.
fn try_step(
    sim: &Sim,
    step: &Step,
    steer: &[(usize, f64)],
    restore: &HashMap<usize, f64>,
    cursor: (f64, f64),
) -> Option<(Sim, Vec<Op>, usize)> {
    let mut s = sim.clone();
    let mut ops = Vec::new();
    for &(id, r) in steer {
        ops.extend(s.set_ratio(id, r)?);
    }
    let old = s.leaf(step.old)?;
    if !safely_closest(&s, old, cursor) || !shape_ok(&s, old, step, cursor) {
        return None;
    }
    s.insert(step.new, cursor);
    ops.push(Op::Unfloat(step.new));
    let new = s.leaf(step.new)?;
    let parent = s.n(new).parent?;
    let Kind::Split { top, ch, .. } = s.n(parent).kind else { return None };
    if ch[step.keep] != old || ch[1 - step.keep] != new {
        return None;
    }
    if s.cfg.preserve_split && top == step.side_by_side {
        return None;
    }
    if let Some(r) = step.ratio {
        ops.extend(s.set_ratio(parent, r)?);
    }
    for &(id, _) in steer {
        let r = *restore.get(&id)?;
        ops.extend(s.set_ratio(id, r)?);
    }
    Some((s, ops, parent))
}

/// The leaf is the closest to the cursor by a clear margin.
fn safely_closest(s: &Sim, leaf: usize, cursor: (f64, f64)) -> bool {
    let d = s.n(leaf).tile.dist2(cursor).sqrt();
    s.leaves().all(|(id, _)| id == leaf || s.n(id).tile.dist2(cursor).sqrt() >= d + CURSOR_MARGIN)
}

/// The leaf will be split in the planned direction, with the new window on
/// the planned side.
fn shape_ok(s: &Sim, leaf: usize, step: &Step, cursor: (f64, f64)) -> bool {
    let b = s.n(leaf).tile;
    let cfg = &s.cfg;
    let wide = b.w - b.h * cfg.split_width_multiplier;
    if cfg.preserve_split && ((step.side_by_side && wide <= ASPECT_MARGIN) || (!step.side_by_side && wide >= -ASPECT_MARGIN)) {
        return false;
    }
    if cfg.force_split != 1 && cfg.force_split != 2 {
        // The new window goes second when the cursor is in the second half.
        let (c, mid) = if cfg.splits_side_by_side(&b) { (cursor.0, b.center().0) } else { (cursor.1, b.center().1) };
        if c < mid + CURSOR_MARGIN {
            return false;
        }
    }
    true
}

/// Ratio changes, cheapest first, that would put the cursor inside the leaf
/// standing for the next split and give it the shape that split needs.
fn steer_candidates(sim: &Sim, step: &Step, cursor: (f64, f64)) -> Vec<Vec<(usize, f64)>> {
    const GRID: [f64; 19] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9];
    const MAX_VARIED: usize = 4;
    let Some(leaf) = sim.leaf(step.old) else { return Vec::new() };
    if sim.work.dist2(cursor) > 0.0 {
        return Vec::new();
    }

    // Ancestors per axis, root first: (node, side of the leaf, can be resized).
    let mut chain: [Vec<(usize, usize, bool)>; 2] = [Vec::new(), Vec::new()];
    let mut child = leaf;
    while let Some(p) = sim.n(child).parent {
        let Kind::Split { top, ch, .. } = sim.n(p).kind else { unreachable!() };
        let side = if ch[0] == child { 0 } else { 1 };
        chain[top as usize].push((p, side, sim.handle(p).is_some()));
        child = p;
    }
    for c in chain.iter_mut() {
        c.reverse();
    }

    // Per axis: (cost, length, assignment) for every way to vary up to
    // MAX_VARIED of the nearest adjustable splits that keeps the cursor in.
    /// Split ratios to set: (sim node, ratio).
    type Assignment = Vec<(usize, f64)>;
    /// (splits changed, total ratio change, tile length, assignment)
    type Choice = (usize, f64, f64, Assignment);
    // With force_split 0 the new window goes second only when the cursor is
    // in the second half of the leaf, along the split.
    let half_axis = (sim.cfg.force_split != 1 && sim.cfg.force_split != 2).then_some(if step.side_by_side { 0 } else { 1 });
    let per_axis = |axis: usize| -> Vec<Choice> {
        let c = &chain[axis];
        let (start, len, p) =
            if axis == 0 { (sim.work.x, sim.work.w, cursor.0) } else { (sim.work.y, sim.work.h, cursor.1) };
        let varied: Vec<usize> = (0..c.len()).rev().filter(|&i| c[i].2).take(MAX_VARIED).collect();
        let mut out = Vec::new();
        // Depth-first over the chain. Candidate ratios for a varied split: its
        // current one, a coarse grid, and ones that put the cut just past the
        // cursor (the tightest tiles that still hold it).
        #[allow(clippy::too_many_arguments)]
        fn walk(
            sim: &Sim,
            c: &[(usize, usize, bool)],
            varied: &[usize],
            k: usize,
            lo: f64,
            hi: f64,
            p: f64,
            half: bool,
            assign: &mut Vec<(usize, f64)>,
            drift: f64,
            out: &mut Vec<Choice>,
        ) {
            if lo >= p - CURSOR_MARGIN || hi <= p + CURSOR_MARGIN {
                return;
            }
            if k == c.len() {
                if !half || p > (lo + hi) / 2.0 + CURSOR_MARGIN {
                    out.push((assign.len(), drift, hi - lo, assign.clone()));
                }
                return;
            }
            let (node, side, _) = c[k];
            let cur = sim.ratio(node);
            let mut options = vec![cur];
            if varied.contains(&k) {
                options.extend(GRID);
                for d in [1.0, 4.0, 16.0, 64.0] {
                    let cut = if side == 0 { p + CURSOR_MARGIN + d } else { p - CURSOR_MARGIN - d };
                    options.push(2.0 * (cut - lo) / (hi - lo));
                }
            }
            let mut seen: Vec<f64> = Vec::new();
            for r in options {
                let r = r.clamp(MIN_RATIO, MAX_RATIO);
                if seen.iter().any(|s| (s - r).abs() < 1e-9) {
                    continue;
                }
                seen.push(r);
                let cut = lo + (hi - lo) / 2.0 * r;
                let (nlo, nhi) = if side == 0 { (lo, cut) } else { (cut, hi) };
                let changed = (r - cur).abs() > 1e-9;
                if changed {
                    assign.push((node, r));
                }
                walk(sim, c, varied, k + 1, nlo, nhi, p, half, assign, drift + (r - cur).abs(), out);
                if changed {
                    assign.pop();
                }
            }
        }
        walk(sim, c, &varied, 0, start, start + len, p, half_axis == Some(axis), &mut Vec::new(), 0.0, &mut out);
        out
    };

    // Keep, per cost, the narrowest and the widest choice: the shape test
    // only ever needs one extreme or the other.
    let extremes = |mut v: Vec<Choice>| {
        v.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.partial_cmp(&b.1).unwrap()));
        let mut keep: Vec<Choice> = Vec::new();
        let max_cost = v.iter().map(|e| e.0).max().unwrap_or(0);
        for cost in 0..=max_cost {
            let at: Vec<_> = v.iter().filter(|e| e.0 == cost).collect();
            if at.is_empty() {
                continue;
            }
            let least = at.iter().min_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).unwrap();
            let min = at.iter().min_by(|a, b| a.2.partial_cmp(&b.2).unwrap()).unwrap();
            let max = at.iter().max_by(|a, b| a.2.partial_cmp(&b.2).unwrap()).unwrap();
            for e in [least, min, max] {
                if !keep.iter().any(|k| k.3 == e.3) {
                    keep.push((*e).clone());
                }
            }
        }
        keep
    };
    let xs = extremes(per_axis(0));
    let ys = extremes(per_axis(1));

    let mut pairs: Vec<(usize, f64, Assignment)> = Vec::new();
    for x in &xs {
        for y in &ys {
            let cost = x.0 + y.0;
            if cost == 0 {
                continue;
            }
            let mut assign = x.3.clone();
            assign.extend(y.3.iter().copied());
            pairs.push((cost, x.1 + y.1, assign));
        }
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.partial_cmp(&b.1).unwrap()));
    pairs.into_iter().map(|(_, _, a)| a).collect()
}

/// How the live windows compare with the target: `true` per window that is
/// within `tol` pixels on every edge.
pub fn matches(live: &[(usize, Rect)], want: &[(usize, Rect)], tol: f64) -> Vec<(usize, bool)> {
    want.iter()
        .map(|(w, r)| (*w, live.iter().any(|(lw, lr)| lw == w && lr.close_to(r, tol))))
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
            assert!(m, "window {w}: got {:?}, want {:?}", got.iter().find(|g| g.0 == w), want.iter().find(|g| g.0 == w));
        }
        assert_eq!(got.len(), want.len());
    }

    fn sbs(ratio: f64, a: Tree, b: Tree) -> Tree {
        Tree::Split { side_by_side: true, ratio, first: Box::new(a), second: Box::new(b) }
    }

    fn tb(ratio: f64, a: Tree, b: Tree) -> Tree {
        Tree::Split { side_by_side: false, ratio, first: Box::new(a), second: Box::new(b) }
    }

    fn leaf(w: usize) -> Tree {
        Tree::Leaf(w)
    }

    /// The layout from the bug report: (Claude over grok) | x.com.
    fn bug_saved() -> Vec<Rect> {
        vec![r(7, 33, 1269, 696), r(7, 737, 1269, 696), r(1284, 33, 1269, 1400)]
    }

    #[test]
    fn infer_bug_layout() {
        let t = infer_tree(&bug_saved(), &omarchy()).unwrap();
        let Tree::Split { side_by_side: true, ratio, first, second } = &t else { panic!("{t:?}") };
        assert!((ratio - 1.0).abs() < 0.01, "{ratio}");
        assert_eq!(**second, leaf(2));
        let Tree::Split { side_by_side: false, ratio, first: a, second: b } = &**first else { panic!("{first:?}") };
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
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy()).into_iter().map(|(_, r)| r).collect();
        assert_eq!(infer_tree(&rects, &omarchy()).unwrap(), t);
    }

    #[test]
    fn infer_three_columns_as_caterpillar() {
        let w = work_1920();
        let t = sbs(0.66, leaf(0), sbs(1.0, leaf(1), leaf(2)));
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy()).into_iter().map(|(_, r)| r).collect();
        let got = infer_tree(&rects, &omarchy()).unwrap();
        let Tree::Split { first, .. } = &got else { panic!() };
        assert_eq!(**first, leaf(0));
        assert_rects(&layout_rects(&got, w, &omarchy()), &layout_rects(&t, w, &omarchy()));
    }

    #[test]
    fn infer_uneven_ratios() {
        let w = work_1920();
        let t = sbs(1.3, tb(0.6, leaf(0), leaf(1)), leaf(2));
        let rects: Vec<Rect> = layout_rects(&t, w, &omarchy()).into_iter().map(|(_, r)| r).collect();
        let got = infer_tree(&rects, &omarchy()).unwrap();
        let Tree::Split { ratio, first, .. } = &got else { panic!() };
        assert!((ratio - 1.3).abs() < 0.002, "{ratio}");
        let Tree::Split { ratio, .. } = &**first else { panic!() };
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
        assert_eq!(t.clone().prune(&|w| w != 2), Some(tb(1.2, leaf(0), leaf(1))));
        assert_eq!(t.clone().prune(&|w| w != 0), Some(sbs(1.0, leaf(1), leaf(2))));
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
        assert_rects(&s.rects(), &[(0, r(7, 33, 949, 1040)), (1, r(964, 33, 949, 1040))]);
        // The cursor is on the border: the tie goes to the older leaf.
        s.insert(2, c);
        assert_rects(&s.rects(), &[(0, r(7, 33, 949, 516)), (1, r(964, 33, 949, 1040)), (2, r(7, 557, 949, 516))]);
        s.remove(1);
        assert_rects(&s.rects(), &[(0, r(7, 33, 1906, 516)), (2, r(7, 557, 1906, 516))]);
        s.insert(1, c);
        assert_rects(&s.rects(), &[(0, r(7, 33, 949, 516)), (1, r(964, 33, 949, 516)), (2, r(7, 557, 1906, 516))]);
        s.resize(2, 0.0, -100.0);
        assert_rects(&s.rects(), &[(0, r(7, 33, 949, 416)), (1, r(964, 33, 949, 416)), (2, r(7, 457, 1906, 616))]);
        s.resize(0, 300.0, 0.0);
        assert_rects(&s.rects(), &[(0, r(7, 33, 1249, 416)), (1, r(1264, 33, 649, 416)), (2, r(7, 457, 1906, 616))]);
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
            &[(0, r(7, 33, 2546, 696)), (1, r(7, 737, 1269, 696)), (2, r(1284, 737, 1269, 696))],
        );
    }

    /// Run a plan against a workspace whose current tree is `live`, the way
    /// Hyprland would, and return the resulting rectangles.
    fn run(plan: &Plan, live: &Sim, cursor: (f64, f64)) -> Vec<(usize, Rect)> {
        let mut s = live.clone();
        for op in &plan.ops {
            s.apply(op, cursor);
        }
        s.rects()
    }

    /// Build `n` windows into a workspace in index order with the cursor at
    /// `c`: a stand-in for whatever state the restore left behind.
    fn messy(work: Rect, n: usize, c: (f64, f64)) -> Sim {
        let mut s = Sim::new(work, omarchy());
        for w in 0..n {
            s.insert(w, c);
        }
        s
    }

    fn check_plan(target: &Tree, work: Rect, cursor: (f64, f64)) -> Plan {
        let cfg = omarchy();
        let plan = plan_rebuild(target, work, cursor, &cfg).unwrap_or_else(|e| panic!("cursor {cursor:?}: {e}"));
        let want = layout_rects(target, work, &cfg);
        assert_rects(&plan.expected, &want);
        let live = messy(work, target.leaves().len(), (work.x + 10.0, work.y + 10.0));
        assert_rects(&run(&plan, &live, cursor), &want);
        plan
    }


    #[test]
    fn plan_bug_layout_cursor_left_or_center() {
        let t = sbs(1.0, tb(1.0, leaf(0), leaf(1)), leaf(2));
        for c in [(300.0, 300.0), (300.0, 1200.0), (1280.0, 735.0), (1200.0, 1400.0)] {
            check_plan(&t, work_2560(), c);
        }
    }

    /// With the cursor far right, Claude's tile would have to reach the
    /// cursor and still be taller than wide: impossible on a 16:9 screen.
    #[test]
    fn plan_bug_layout_cursor_far_right_is_refused() {
        let t = sbs(1.0, tb(1.0, leaf(0), leaf(1)), leaf(2));
        let e = plan_rebuild(&t, work_2560(), (2400.0, 700.0), &omarchy()).unwrap_err();
        assert!(e.contains("above/below next to window 0"), "{e}");
    }

    #[test]
    fn plan_two_three_four_caterpillars() {
        let w = work_1920();
        let trees = [
            sbs(1.0, leaf(0), leaf(1)),
            sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2))),
            sbs(1.0, leaf(0), tb(1.0, leaf(1), sbs(1.0, leaf(2), leaf(3)))),
        ];
        // Which cursor positions (x in 5% steps, y in 25% steps) work.
        let expected = [
            // Two side by side: anywhere.
            "xxxxxxxxxxxxxxxxxxxxx/xxxxxxxxxxxxxxxxxxxxx/xxxxxxxxxxxxxxxxxxxxx/xxxxxxxxxxxxxxxxxxxxx/xxxxxxxxxxxxxxxxxxxxx",
            // 0 | (1 / 2): the right column must hold the cursor and stay
            // taller than wide, so the cursor must be right of about w - h.
            "...........xxxxxxxxxx/..........xxxxxxxxxxx/..........xxxxxxxxxxx/..........xxxxxxxxxxx/...........xxxxxxxxxx",
            // 0 | (1 / (2 | 3)): a fourth window can be parked to shape the
            // others, which helps everywhere but along the top edge.
            "...................../..xxxxxxxxxxxxxxxxxx./..xxxxxxxxxxxxxxxxxx./..xxxxxxxxxxxxxxxxxxx/...........xxxxxxxxxx",
        ];
        for (t, want) in trees.iter().zip(expected) {
            let mut map = String::new();
            for fy in 0..=4 {
                if fy > 0 {
                    map.push('/');
                }
                for fx in 0..=20 {
                    let c = (w.x + w.w * fx as f64 / 20.0, w.y + w.h * fy as f64 / 4.0);
                    match plan_rebuild(t, w, c, &omarchy()) {
                        Ok(_) => {
                            check_plan(t, w, c);
                            map.push('x');
                        }
                        Err(_) => map.push('.'),
                    }
                }
            }
            assert_eq!(map, want, "{t:?}");
        }
    }

    /// Whatever the cursor and the target, a plan that is returned reaches
    /// the target from any starting tree.
    #[test]
    fn plans_are_correct_or_refused() {
        let w = work_2560();
        let trees = [
            sbs(1.0, tb(1.0, leaf(0), leaf(1)), leaf(2)),
            sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2))),
            sbs(0.7, leaf(0), tb(1.4, leaf(1), sbs(0.8, leaf(2), leaf(3)))),
            sbs(1.0, tb(1.0, leaf(0), leaf(1)), tb(1.0, leaf(2), leaf(3))),
            tb(1.0, leaf(0), leaf(1)),
            sbs(1.0, leaf(0), sbs(1.0, leaf(1), leaf(2))),
        ];
        for t in &trees {
            for fx in 0..=10 {
                for fy in 0..=4 {
                    let c = (w.x + w.w * fx as f64 / 10.0, w.y + w.h * fy as f64 / 4.0);
                    if let Ok(plan) = plan_rebuild(t, w, c, &omarchy()) {
                        let want = layout_rects(t, w, &omarchy());
                        for start in [(10.0, 40.0), (2500.0, 1400.0), c] {
                            assert_rects(&run(&plan, &messy(w, t.leaves().len(), start), c), &want);
                        }
                    }
                }
            }
        }
    }

    /// A root split top/bottom on a landscape screen cannot be built: the
    /// only leaf to split is the whole screen, which is wider than tall.
    #[test]
    fn search_is_quick_enough() {
        // Worst case: a five-window target that is impossible from here, so
        // the search runs out its budget.
        let t = tb(1.0, leaf(0), sbs(1.0, leaf(1), tb(1.0, leaf(2), sbs(1.0, leaf(3), leaf(4)))));
        let start = std::time::Instant::now();
        assert!(plan_rebuild(&t, work_2560(), (2550.0, 40.0), &omarchy()).is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "{:?}", start.elapsed());
    }

    #[test]
    fn plan_refuses_impossible_root() {
        assert!(plan_rebuild(&tb(1.0, leaf(0), leaf(1)), work_2560(), (900.0, 500.0), &omarchy()).is_err());
    }

    #[test]
    fn plan_grid_and_uneven_ratios() {
        let w = work_1920();
        let grid = sbs(1.0, tb(1.0, leaf(0), leaf(1)), tb(1.0, leaf(2), leaf(3)));
        let uneven = sbs(1.3, tb(0.6, leaf(0), leaf(1)), leaf(2));
        for c in [(960.0, 540.0), (300.0, 300.0), (500.0, 900.0)] {
            check_plan(&grid, w, c);
            check_plan(&uneven, w, c);
        }
    }

    #[test]
    fn plan_single_window_needs_nothing_but_no_floats() {
        let plan = check_plan(&leaf(0), work_1920(), (960.0, 540.0));
        assert!(plan.ops.is_empty());
    }

    #[test]
    fn plan_ops_only_float_what_they_unfloat() {
        let t = sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2)));
        let plan = check_plan(&t, work_1920(), (960.0, 540.0));
        let floats: Vec<usize> = plan.ops.iter().filter_map(|o| if let Op::Float(w) = o { Some(*w) } else { None }).collect();
        let mut unfloats: Vec<usize> = plan.ops.iter().filter_map(|o| if let Op::Unfloat(w) = o { Some(*w) } else { None }).collect();
        unfloats.sort();
        assert_eq!(floats, unfloats);
        assert!(!floats.contains(&0), "the anchor stays tiled");
    }

    #[test]
    fn plan_force_split_one() {
        let cfg = DwindleConfig { force_split: 1, ..omarchy() };
        let w = work_1920();
        let t = sbs(1.0, leaf(0), tb(1.0, leaf(1), leaf(2)));
        let plan = plan_rebuild(&t, w, (900.0, 500.0), &cfg).unwrap();
        let mut s = Sim::new(w, cfg);
        for i in 0..3 {
            s.insert(i, (10.0, 40.0));
        }
        for op in &plan.ops {
            s.apply(op, (900.0, 500.0));
        }
        assert_rects(&s.rects(), &layout_rects(&t, w, &cfg));
    }

    #[test]
    fn refuses_unmodelled_settings() {
        let cfg = DwindleConfig { smart_split: true, ..omarchy() };
        assert!(plan_rebuild(&leaf(0), work_1920(), (1.0, 1.0), &cfg).is_err());
    }
}
