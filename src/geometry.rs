//! Pure geometry: how media is placed on a monitor and how much desktop is visible.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self { left, top, right, bottom }
    }
    pub fn width(&self) -> i32 {
        self.right.saturating_sub(self.left).max(0)
    }
    pub fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top).max(0)
    }
    pub fn area(&self) -> i64 {
        i64::from(self.width()) * i64::from(self.height())
    }
    fn intersect(&self, o: &Rect) -> Option<Rect> {
        let r = Rect::new(
            self.left.max(o.left),
            self.top.max(o.top),
            self.right.min(o.right),
            self.bottom.min(o.bottom),
        );
        (r.left < r.right && r.top < r.bottom).then_some(r)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    /// Cover the whole monitor, cropping what does not fit.
    #[default]
    Fill,
    /// Show the whole media, with black bars.
    #[serde(rename = "fit")]
    Contain,
    /// Ignore the aspect ratio.
    Stretch,
}

/// Returns `(source crop, destination)` for media of size `src` on a surface of size `dst`.
pub fn place(src: (u32, u32), dst: (u32, u32), fit: Fit) -> (Rect, Rect) {
    let (sw, sh) = (f64::from(src.0.max(1)), f64::from(src.1.max(1)));
    let (dw, dh) = (f64::from(dst.0.max(1)), f64::from(dst.1.max(1)));
    let full_src = Rect::new(0, 0, sw as i32, sh as i32);
    let full_dst = Rect::new(0, 0, dw as i32, dh as i32);
    let centred = |outer_w: f64, outer_h: f64, w: f64, h: f64| {
        let w = w.round().clamp(1.0, outer_w);
        let h = h.round().clamp(1.0, outer_h);
        let left = ((outer_w - w) / 2.0).floor() as i32;
        let top = ((outer_h - h) / 2.0).floor() as i32;
        Rect::new(left, top, left + w as i32, top + h as i32)
    };
    match fit {
        Fit::Stretch => (full_src, full_dst),
        Fit::Fill => {
            let scale = (dw / sw).max(dh / sh);
            (centred(sw, sh, dw / scale, dh / scale), full_dst)
        }
        Fit::Contain => {
            let scale = (dw / sw).min(dh / sh);
            (full_src, centred(dw, dh, sw * scale, sh * scale))
        }
    }
}

/// Whether so little of `area` is left uncovered that animating it is pointless.
pub fn is_hidden(area: Rect, covers: &[Rect]) -> bool {
    if area.area() == 0 {
        return true;
    }
    let mut visible = vec![area];
    for cover in covers {
        let mut next = Vec::with_capacity(visible.len() + 3);
        for r in visible {
            let Some(hit) = r.intersect(cover) else {
                next.push(r);
                continue;
            };
            let parts = [
                Rect::new(r.left, r.top, r.right, hit.top),
                Rect::new(r.left, hit.bottom, r.right, r.bottom),
                Rect::new(r.left, hit.top, hit.left, hit.bottom),
                Rect::new(hit.right, hit.top, r.right, hit.bottom),
            ];
            next.extend(parts.into_iter().filter(|p| p.area() > 0));
        }
        visible = next;
    }
    let left: i64 = visible.iter().map(Rect::area).sum();
    left * 100 < area.area()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_crops_landscape_video_on_portrait_monitor() {
        let (src, dst) = place((1920, 1080), (1080, 2560), Fit::Fill);
        assert_eq!(dst, Rect::new(0, 0, 1080, 2560));
        assert_eq!(src.height(), 1080);
        assert_eq!(src.width(), 456);
        assert_eq!(src.left, (1920 - 456) / 2);
    }

    #[test]
    fn fit_letterboxes() {
        let (src, dst) = place((1920, 1080), (1080, 2560), Fit::Contain);
        assert_eq!(src, Rect::new(0, 0, 1920, 1080));
        assert_eq!((dst.width(), dst.height()), (1080, 608));
        assert_eq!(dst.top, 976);
    }

    #[test]
    fn stretch_and_exact_match_use_everything() {
        for fit in [Fit::Fill, Fit::Contain, Fit::Stretch] {
            let (src, dst) = place((1920, 1080), (1920, 1080), fit);
            assert_eq!(src, Rect::new(0, 0, 1920, 1080));
            assert_eq!(dst, src);
        }
    }

    #[test]
    fn degenerate_sizes_stay_inside_bounds() {
        for src in [(0, 0), (1, 10_000), (10_000, 1)] {
            for fit in [Fit::Fill, Fit::Contain, Fit::Stretch] {
                let (s, d) = place(src, (1920, 1080), fit);
                assert!(s.area() > 0 && d.area() > 0, "{src:?} {fit:?}");
                assert!(s.left >= 0 && s.top >= 0 && d.left >= 0 && d.top >= 0);
                assert!(d.right <= 1920 && d.bottom <= 1080);
            }
        }
    }

    const MON: Rect = Rect::new(-1080, -1190, 0, 1370);

    #[test]
    fn empty_desktop_is_visible() {
        assert!(!is_hidden(MON, &[]));
        assert!(!is_hidden(MON, &[Rect::new(0, 0, 1920, 1080)]));
    }

    #[test]
    fn maximised_window_hides_even_when_oversized() {
        assert!(is_hidden(MON, &[Rect::new(-1088, -1198, 8, 1378)]));
    }

    #[test]
    fn snapped_windows_hide_together_but_not_alone() {
        let top = Rect::new(-1080, -1190, 0, 90);
        let bottom = Rect::new(-1080, 90, 0, 1370);
        assert!(!is_hidden(MON, &[top]));
        assert!(is_hidden(MON, &[top, bottom]));
        assert!(!is_hidden(MON, &[top, top]));
    }
}
