//! Conservative Wayland damage for consecutive presentations of one retained GPUI scene.
//! All coordinates are physical buffer pixels. None requests a full presentation.
pub(super) struct Frame {
    pub(super) revision: u64,
    pub(super) size: [u32; 2],
    pub(super) bounds: Vec<[f32; 4]>, // left, top, right, bottom
}

impl Frame {
    pub(super) fn damage(&self, old: &Self) -> Option<Vec<[u32; 4]>> {
        if self.revision == 0
            || self.revision != old.revision
            || self.size != old.size
            || self.bounds.len() != old.bounds.len()
            || !(1..=64).contains(&self.bounds.len())
        {
            return None;
        }
        self.bounds
            .iter()
            .zip(&old.bounds)
            .map(|(a, b)| {
                // Validate both footprints before min/max can silently discard a NaN.
                for r in [a, b] {
                    if !r.iter().all(|x| x.is_finite()) || r[0] >= r[2] || r[1] >= r[3] {
                        return None;
                    }
                }
                // Include the previous pose and a two-pixel filter/antialias margin.
                let x = (a[0].min(b[0]).floor() - 2.0).max(0.0) as u32;
                let y = (a[1].min(b[1]).floor() - 2.0).max(0.0) as u32;
                let right = ((a[2].max(b[2]).ceil() + 2.0) as u32).min(self.size[0]);
                let bottom = ((a[3].max(b[3]).ceil() + 2.0) as u32).min(self.size[1]);
                if right <= x || bottom <= y {
                    return None;
                }
                Some([x, y, right - x, bottom - y])
            })
            .collect()
    }
}
