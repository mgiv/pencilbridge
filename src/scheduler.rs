//! Pointer-prioritised ("foveated") tile scheduling.
//!
//! The stream divides every frame into tiles. Only tiles whose pixels changed
//! since the last sent state become dirty. When a whole-screen change arrives
//! the encoder sends one complete JPEG; otherwise it sends dirty tiles in this
//! order:
//!
//! 1. Hot tiles - dirty tiles within a small radius of an active focus: the
//!    tablet pointer (Apple Pencil, including its predicted position a few
//!    tens of milliseconds ahead) and/or the real PC mouse cursor (including
//!    its predicted position from smoothed motion). These are sent first, at
//!    the highest tile quality.
//! 2. Background tiles - remaining dirty tiles, ordered by distance to the
//!    nearest active focus minus an age bonus, filled in while the per-tick
//!    byte budget lasts. Ageing guarantees every dirty tile eventually reaches
//!    the client.
//!
//! The result is that local updates around either the Apple Pencil (ink
//! appearing under the tip while drawing) or the PC mouse cursor (moving or
//! hovering over controls while watching the tablet) reach the client first
//! even when the rest of the screen is changing or bandwidth is tight.

pub const TILE_SIZE: u32 = 128;
/// Hot zone radius as a multiple of the tile size.
pub const HOT_RADIUS_TILES: f32 = 1.6;
/// How far ahead (seconds) the pen is extrapolated from its smoothed velocity.
pub const PEN_LOOKAHEAD_SECS: f32 = 0.06;
/// Each tick a background tile waits lowers its effective distance by this many pixels.
pub const AGE_RELIEF_PX_PER_TICK: f32 = 160.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub index: u16,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub cx: f32,
    pub cy: f32,
}

#[derive(Clone, Debug)]
pub struct TileGrid {
    pub width: u32,
    pub height: u32,
    pub tile_size: u32,
    pub cols: u32,
    pub rows: u32,
    pub tiles: Vec<Tile>,
}

impl TileGrid {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_tile_size(width, height, TILE_SIZE)
    }

    pub fn with_tile_size(width: u32, height: u32, tile_size: u32) -> Self {
        let tile_size = tile_size.max(1);
        let cols = width.div_ceil(tile_size);
        let rows = height.div_ceil(tile_size);
        let mut tiles = Vec::with_capacity((cols * rows) as usize);
        for ty in 0..rows {
            for tx in 0..cols {
                let x = tx * tile_size;
                let y = ty * tile_size;
                let w = (width - x).min(tile_size);
                let h = (height - y).min(tile_size);
                tiles.push(Tile {
                    index: (ty * cols + tx) as u16,
                    x,
                    y,
                    w,
                    h,
                    cx: x as f32 + w as f32 * 0.5,
                    cy: y as f32 + h as f32 * 0.5,
                });
            }
        }
        Self {
            width,
            height,
            tile_size,
            cols,
            rows,
            tiles,
        }
    }

    /// Tile containing a stream-pixel coordinate.
    pub fn tile_at(&self, x: f32, y: f32) -> Option<usize> {
        if x < 0.0 || y < 0.0 || x >= self.width as f32 || y >= self.height as f32 {
            return None;
        }
        let tx = (x as u32) / self.tile_size;
        let ty = (y as u32) / self.tile_size;
        if tx >= self.cols || ty >= self.rows {
            return None;
        }
        Some((ty * self.cols + tx) as usize)
    }
}

/// A tracked pointer's focus in stream pixel coordinates: current point p0
/// and predicted point p1 after lookahead. Used for the tablet pointer and the
/// real PC mouse cursor.
#[derive(Clone, Copy, Debug, Default)]
pub struct PenFocus {
    pub active: bool,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl PenFocus {
    /// Build from a normalized pen position, velocity (normalized units/second)
    /// and the stream dimensions.
    pub fn from_normalized(
        active: bool,
        x: f32,
        y: f32,
        vx_per_sec: f32,
        vy_per_sec: f32,
        stream_w: u32,
        stream_h: u32,
    ) -> Self {
        let w = stream_w as f32;
        let h = stream_h as f32;
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let px = x * w;
        let py = y * h;
        let (x1, y1) = if active {
            (
                ((x + vx_per_sec * PEN_LOOKAHEAD_SECS).clamp(0.0, 1.0)) * w,
                ((y + vy_per_sec * PEN_LOOKAHEAD_SECS).clamp(0.0, 1.0)) * h,
            )
        } else {
            (px, py)
        };
        Self {
            active,
            x0: px,
            y0: py,
            x1: x1,
            y1: y1,
        }
    }
}

/// Parameters for one planning pass.
#[derive(Clone, Copy, Debug)]
pub struct PlanContext {
    /// Tablet pen/pointer focus (drives hot tiles and background ordering).
    pub focus: PenFocus,
    /// Real PC mouse cursor focus, prioritised beside the pen when active.
    pub cursor: PenFocus,
    /// Send a full frame instead of tiles when this fraction of tiles is dirty.
    pub full_ratio: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlannedTile {
    pub index: usize,
    pub hot: bool,
    /// Distance from tile centre to the pen segment (stream pixels).
    pub dist: f32,
    /// Ordering key among background tiles (lower is earlier).
    pub priority: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FramePlan {
    /// Encode and send the whole frame as one JPEG.
    pub full: bool,
    /// Dirty tiles in send order (empty when full is true or nothing is dirty).
    pub tiles: Vec<PlannedTile>,
}

/// Stateful scheduler; keeps per-tile dirty age so background tiles cannot starve.
#[derive(Clone, Debug)]
pub struct FoveatedScheduler {
    dirty_age: Vec<u32>,
}

impl FoveatedScheduler {
    pub fn new(tile_count: usize) -> Self {
        Self {
            dirty_age: vec![0; tile_count],
        }
    }

    pub fn ensure_capacity(&mut self, tile_count: usize) {
        if self.dirty_age.len() != tile_count {
            self.dirty_age = vec![0; tile_count];
        }
    }

    pub fn tile_count(&self) -> usize {
        self.dirty_age.len()
    }

    pub fn mark_sent(&mut self, index: usize) {
        if let Some(age) = self.dirty_age.get_mut(index) {
            *age = 0;
        }
    }

    pub fn mark_all_sent(&mut self) {
        self.dirty_age.fill(0);
    }

    /// Rank dirty tiles for one frame.
    ///
    /// dirty must contain unique tile indices. The scheduler records dirty age;
    /// callers do not need to call mark_sent for tiles they end up not sending.
    pub fn plan(&mut self, grid: &TileGrid, dirty: &[usize], ctx: &PlanContext) -> FramePlan {
        let n = grid.tiles.len();
        if self.dirty_age.len() != n {
            self.dirty_age = vec![0; n];
        }
        if dirty.is_empty() || n == 0 {
            return FramePlan {
                full: false,
                tiles: Vec::new(),
            };
        }

        let mut dirty_mask = vec![false; n];
        for &idx in dirty {
            if idx < n {
                dirty_mask[idx] = true;
            }
        }
        for i in 0..n {
            if dirty_mask[i] {
                self.dirty_age[i] = self.dirty_age[i].saturating_add(1);
            } else {
                self.dirty_age[i] = 0;
            }
        }

        // A full_ratio above 1 (e.g. 2.0) disables complete-frame collapse for
        // this tick; the encoder uses that to pace full frames during rapid motion.
        let safe_ratio = if ctx.full_ratio.is_finite() {
            ctx.full_ratio.clamp(0.05, 2.0)
        } else {
            1.0
        };
        if dirty.len() as f32 / n as f32 >= safe_ratio {
            return FramePlan {
                full: true,
                tiles: Vec::new(),
            };
        }

        let hot_radius = HOT_RADIUS_TILES * grid.tile_size as f32;
        let mut hot = Vec::new();
        let mut background = Vec::new();
        for &idx in dirty {
            let Some(tile) = grid.tiles.get(idx) else {
                continue;
            };
            // Score against every active focus (tablet pointer and system
            // cursor) so areas around both stay hot at the same time. When no
            // focus is active, distance to the tablet pointer still orders
            // background tiles deterministically.
            let mut nearest = f32::INFINITY;
            let mut any_active = false;
            for focus in [ctx.focus, ctx.cursor] {
                if !focus.active {
                    continue;
                }
                any_active = true;
                nearest = nearest.min(point_segment_distance(
                    tile.cx, tile.cy, focus.x0, focus.y0, focus.x1, focus.y1,
                ));
            }
            let dist = if any_active {
                nearest
            } else {
                point_segment_distance(
                    tile.cx,
                    tile.cy,
                    ctx.focus.x0,
                    ctx.focus.y0,
                    ctx.focus.x1,
                    ctx.focus.y1,
                )
            };
            let is_hot = any_active && dist <= hot_radius;
            let planned = PlannedTile {
                index: idx,
                hot: is_hot,
                dist,
                priority: dist - self.dirty_age[idx] as f32 * AGE_RELIEF_PX_PER_TICK,
            };
            if is_hot {
                hot.push(planned);
            } else {
                background.push(planned);
            }
        }
        hot.sort_by(|a, b| a.dist.total_cmp(&b.dist).then(a.index.cmp(&b.index)));
        background.sort_by(|a, b| {
            a.priority
                .total_cmp(&b.priority)
                .then(a.dist.total_cmp(&b.dist))
                .then(a.index.cmp(&b.index))
        });
        hot.extend(background);
        FramePlan {
            full: false,
            tiles: hot,
        }
    }
}

/// Euclidean distance from point P to segment AB.
pub fn point_segment_distance(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let len_sq = abx * abx + aby * aby;
    if len_sq <= f32::EPSILON {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * abx + (py - ay) * aby) / len_sq).clamp(0.0, 1.0);
    let cx = ax + abx * t;
    let cy = ay + aby * t;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(active: bool, x: f32, y: f32, vx: f32, vy: f32, w: u32, h: u32) -> PlanContext {
        PlanContext {
            focus: PenFocus::from_normalized(active, x, y, vx, vy, w, h),
            cursor: PenFocus::default(),
            full_ratio: 0.5,
        }
    }

    fn dual_ctx(pen: PenFocus, cursor: PenFocus, full_ratio: f32) -> PlanContext {
        PlanContext {
            focus: pen,
            cursor,
            full_ratio,
        }
    }

    #[test]
    fn grid_covers_uneven_edges() {
        let grid = TileGrid::new(1440, 810);
        assert_eq!((grid.cols, grid.rows), (12, 7));
        assert_eq!(grid.tiles.len(), 84);
        let last = grid.tiles.last().unwrap();
        assert_eq!((last.x, last.y, last.w, last.h), (1408, 768, 32, 42));
        assert_eq!(grid.tile_at(1439.0, 809.0), Some(83));
        assert_eq!(grid.tile_at(-1.0, 5.0), None);
    }

    #[test]
    fn hot_dirty_tiles_are_sent_before_closer_background_tiles() {
        let grid = TileGrid::new(1024, 1024); // 8x8
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        // Pen in tile 0 (top-left). Dirty: a far tile, a mid tile and the pen tile.
        let dirty = vec![63, 35, 0];
        let plan = sched.plan(&grid, &dirty, &ctx(true, 0.05, 0.05, 0.0, 0.0, 1024, 1024));
        assert!(!plan.full);
        assert_eq!(plan.tiles[0].index, 0);
        assert!(plan.tiles[0].hot);
        assert!(!plan.tiles[1].hot);
        assert!(!plan.tiles[2].hot);
        assert!(plan.tiles[1].dist <= plan.tiles[2].dist);
    }

    #[test]
    fn lookahead_makes_a_tile_ahead_of_a_fast_pen_hot() {
        let grid = TileGrid::new(1280, 256); // 10 tiles in one row
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        // Pen near x=64 moving right at 2.5 screen-widths/sec: 0.15 * 1280 = 192 px ahead.
        let dirty = vec![9, 1, 8, 0];
        let plan = sched.plan(&grid, &dirty, &ctx(true, 0.05, 0.5, 2.5, 0.0, 1280, 256));
        assert!(!plan.full);
        let hot_indices: Vec<usize> = plan
            .tiles
            .iter()
            .filter(|t| t.hot)
            .map(|t| t.index)
            .collect();
        assert_eq!(
            hot_indices,
            vec![0, 1],
            "pen tile and tile ahead should be hot: {plan:?}"
        );
        let first_bg = plan.tiles.iter().position(|t| !t.hot).unwrap();
        assert_eq!(first_bg, 2);
        assert!(plan.tiles[..first_bg].iter().all(|t| t.hot));
    }

    #[test]
    fn background_tiles_age_so_none_starve() {
        let grid = TileGrid::new(1024, 128); // 8 tiles in one row
        assert_eq!(grid.tiles.len(), 8);
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        let c = ctx(true, 0.02, 0.5, 0.0, 0.0, 1024, 128);
        // Tile 0 is hot; tile 7 is far; tile 6 is less far. Only one background
        // tile fits in the budget each tick, so ageing must alternate them.
        let mut first_bg = Vec::new();
        for _ in 0..4 {
            let plan = sched.plan(&grid, &[0, 6, 7], &c);
            assert_eq!(plan.tiles[0].index, 0);
            assert!(plan.tiles[0].hot);
            assert!(!plan.tiles[1].hot);
            let bg = plan.tiles[1].index;
            first_bg.push(bg);
            sched.mark_sent(0);
            sched.mark_sent(bg);
        }
        assert_eq!(
            first_bg,
            vec![6, 7, 6, 7],
            "ageing should give the far tile a turn"
        );
        // Once tile 7 is sent its age resets, so the nearer tile 6 leads again.
        let plan = sched.plan(&grid, &[0, 6, 7], &c);
        assert_eq!(plan.tiles[1].index, 6);
        assert_eq!(plan.tiles[2].index, 7);
    }

    #[test]
    fn mostly_dirty_frames_switch_to_full_frame() {
        let grid = TileGrid::new(512, 512); // 16 tiles
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        let mut c = ctx(true, 0.5, 0.5, 0.0, 0.0, 512, 512);
        c.full_ratio = 0.35;
        let six: Vec<usize> = (0..6).collect();
        assert!(sched.plan(&grid, &six, &c).full); // 6/16 = 0.375 >= 0.35
        let five: Vec<usize> = (0..5).collect();
        assert!(!sched.plan(&grid, &five, &c).full); // 5/16 = 0.3125
        let empty = sched.plan(&grid, &[], &c);
        assert!(!empty.full && empty.tiles.is_empty());
    }

    #[test]
    fn full_ratio_above_one_disables_full_frames_for_a_tick() {
        let grid = TileGrid::new(512, 512); // 16 tiles
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        let all: Vec<usize> = (0..16).collect();
        let mut c = ctx(false, 0.5, 0.5, 0.0, 0.0, 512, 512);
        c.full_ratio = 2.0;
        let plan = sched.plan(&grid, &all, &c);
        assert!(!plan.full);
        assert_eq!(plan.tiles.len(), 16);
    }

    #[test]
    fn inactive_pen_has_no_hot_tiles() {
        let grid = TileGrid::new(512, 512);
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        let plan = sched.plan(
            &grid,
            &[0, 1, 15],
            &ctx(false, 0.05, 0.05, 0.0, 0.0, 512, 512),
        );
        assert!(plan.tiles.iter().all(|t| !t.hot));
        assert_eq!(plan.tiles[0].index, 0);
        assert_eq!(plan.tiles.last().unwrap().index, 15);
    }

    #[test]
    fn cursor_is_hot_even_when_pen_is_elsewhere_or_inactive() {
        let grid = TileGrid::new(1024, 1024); // 8x8 tiles
        let cursor = PenFocus::from_normalized(true, 0.94, 0.94, 0.0, 0.0, 1024, 1024);
        // Pen at top-left tile 0, cursor at bottom-right tile 63. Dirty tiles:
        // both focus tiles plus a far-from-both middle tile.
        let dirty = vec![63, 27, 0];
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        let plan = sched.plan(
            &grid,
            &dirty,
            &dual_ctx(
                PenFocus::from_normalized(true, 0.05, 0.05, 0.0, 0.0, 1024, 1024),
                cursor,
                0.5,
            ),
        );
        assert!(!plan.full);
        let hot: Vec<usize> = plan
            .tiles
            .iter()
            .filter(|t| t.hot)
            .map(|t| t.index)
            .collect();
        assert_eq!(
            hot,
            vec![63, 0],
            "both pen and cursor tiles stay hot: {plan:?}"
        );
        let bg_first = plan.tiles.iter().position(|t| !t.hot).unwrap();
        assert_eq!(bg_first, 2);
        assert_eq!(plan.tiles[2].index, 27);

        // With the pen inactive the cursor alone still drives hot tiles.
        let plan = sched.plan(
            &grid,
            &dirty,
            &dual_ctx(
                PenFocus::from_normalized(false, 0.05, 0.05, 0.0, 0.0, 1024, 1024),
                cursor,
                0.5,
            ),
        );
        let hot: Vec<usize> = plan
            .tiles
            .iter()
            .filter(|t| t.hot)
            .map(|t| t.index)
            .collect();
        assert_eq!(hot, vec![63]);
        assert_eq!(plan.tiles[0].index, 63, "cursor tile is sent first");
        assert!(!plan.tiles[1].hot);
    }

    #[test]
    fn cursor_lookahead_makes_tiles_ahead_of_a_fast_cursor_hot() {
        let grid = TileGrid::new(1280, 256); // 10 tiles in one row
        let mut sched = FoveatedScheduler::new(grid.tiles.len());
        // Cursor near x=64 moving right at 2.5 screen-widths/sec: ~192 px ahead.
        let cursor = PenFocus::from_normalized(true, 0.05, 0.5, 2.5, 0.0, 1280, 256);
        let plan = sched.plan(
            &grid,
            &[9, 1, 0],
            &dual_ctx(PenFocus::default(), cursor, 0.5),
        );
        let hot: Vec<usize> = plan
            .tiles
            .iter()
            .filter(|t| t.hot)
            .map(|t| t.index)
            .collect();
        assert_eq!(hot, vec![0, 1], "cursor tile and lookahead tile: {plan:?}");
        let bg_first = plan.tiles.iter().position(|t| !t.hot).unwrap();
        assert_eq!(plan.tiles[bg_first].index, 9);
    }

    #[test]
    fn segment_distance_handles_degenerate_and_endpoints() {
        assert!((point_segment_distance(3.0, 4.0, 0.0, 0.0, 0.0, 0.0) - 5.0).abs() < 1e-5);
        assert!((point_segment_distance(0.0, 4.0, 0.0, 0.0, 10.0, 0.0) - 4.0).abs() < 1e-5);
        assert!((point_segment_distance(13.0, 4.0, 0.0, 0.0, 10.0, 0.0) - 5.0).abs() < 1e-5);
        assert!((point_segment_distance(5.0, 3.0, 0.0, 0.0, 10.0, 0.0) - 3.0).abs() < 1e-5);
    }
}
