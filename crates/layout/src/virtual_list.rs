//! Variable-height virtualized list index (prefix-sum offsets + O(log N) viewport culling)
//! ensuring dense SDK timelines stay well under Vellum's `MAX_PRIMS = 65_536` SSBO cap.

#[derive(Debug, Clone, Default)]
pub struct VirtualList {
    /// Cached height of each block (in physical or logical px).
    heights: Vec<f32>,
    /// Exclusive prefix sums: `offsets[i]` is the top Y of block `i`, `offsets[len]` is total height.
    offsets: Vec<f32>,
    pub scroll_y: f32,
    pub sticky_bottom: bool,
    pub layout_width: f32,
    pub atlas_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisibleSlice {
    pub start_idx: usize,
    pub end_idx: usize,
    pub total_height: f32,
}

impl VirtualList {
    pub fn new() -> Self {
        Self {
            heights: Vec::new(),
            offsets: vec![0.0],
            scroll_y: 0.0,
            sticky_bottom: true,
            layout_width: 0.0,
            atlas_epoch: 0,
        }
    }

    pub fn total_height(&self) -> f32 {
        *self.offsets.last().unwrap_or(&0.0)
    }

    pub fn len(&self) -> usize {
        self.heights.len()
    }

    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }

    pub fn item_top(&self, idx: usize) -> f32 {
        self.offsets.get(idx).copied().unwrap_or(0.0)
    }

    pub fn item_height(&self, idx: usize) -> f32 {
        self.heights.get(idx).copied().unwrap_or(0.0)
    }

    /// Replaces all block heights and recomputes prefix sums in O(N).
    pub fn set_heights(&mut self, heights: Vec<f32>, gap: f32, viewport_h: f32) {
        self.heights = heights;
        self.offsets.clear();
        self.offsets.reserve(self.heights.len() + 1);
        let mut acc = 0.0f32;
        self.offsets.push(0.0);
        for (i, &h) in self.heights.iter().enumerate() {
            acc += h;
            if i + 1 < self.heights.len() {
                acc += gap;
            }
            self.offsets.push(acc);
        }
        self.clamp_scroll(viewport_h);
    }

    pub fn scroll_by(&mut self, dy: f32, viewport_h: f32) {
        let max_scroll = (self.total_height() - viewport_h).max(0.0);
        self.scroll_y = (self.scroll_y + dy).clamp(0.0, max_scroll);
        self.sticky_bottom = (max_scroll - self.scroll_y) <= 12.0;
    }

    pub fn clamp_scroll(&mut self, viewport_h: f32) {
        let max_scroll = (self.total_height() - viewport_h).max(0.0);
        if self.sticky_bottom {
            self.scroll_y = max_scroll;
        } else {
            self.scroll_y = self.scroll_y.clamp(0.0, max_scroll);
        }
    }

    /// Binary-searches the visible block range `[start_idx..end_idx)` for `[scroll_y, scroll_y + viewport_h]`.
    pub fn visible_slice(&self, viewport_h: f32, overscan: f32) -> VisibleSlice {
        let n = self.heights.len();
        let total_height = self.total_height();
        if n == 0 {
            return VisibleSlice {
                start_idx: 0,
                end_idx: 0,
                total_height: 0.0,
            };
        }
        let top = (self.scroll_y - overscan).max(0.0);
        let bottom = self.scroll_y + viewport_h + overscan;

        // First block whose bottom (`offsets[i + 1]`) > `top`
        let start_idx = self.offsets[1..]
            .partition_point(|&b| b <= top)
            .min(n.saturating_sub(1));

        // First block whose top (`offsets[i]`) >= `bottom`
        let end_idx = self.offsets[..n]
            .partition_point(|&t| t < bottom)
            .max(start_idx + 1)
            .min(n);

        VisibleSlice {
            start_idx,
            end_idx,
            total_height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_search_culls_offscreen_blocks_accurately() {
        let mut vl = VirtualList::new();
        vl.sticky_bottom = false;
        vl.set_heights(vec![100.0; 100], 10.0, 300.0);
        vl.scroll_y = 1100.0; // starts at item 10 (10 * 110)
        let vis = vl.visible_slice(300.0, 0.0);
        assert_eq!(vis.start_idx, 10);
        assert_eq!(vis.end_idx, 13);
    }
}
