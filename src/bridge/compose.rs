//! Pixels: images, regions and blending. No protocol code here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }
impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x as f64 && y >= self.y as f64 && x < self.x as f64 + self.w as f64 && y < self.y as f64 + self.h as f64
    }
}

/// Later entries win, matching wl_region.add/subtract order.
pub fn region_contains(r: &[(bool, Rect)], x: f64, y: f64) -> bool {
    r.iter().rev().find(|(_, r)| r.contains(x, y)).is_some_and(|(add, _)| *add)
}

/// Tightly packed premultiplied BGRA, as Wayland's little-endian ARGB8888 lays it out.
#[derive(Debug, Clone, Default)]
pub struct Image { pub w: i32, pub h: i32, pub data: Vec<u8>, pub opaque: bool }

impl Image {
    pub fn black(w: i32, h: i32) -> Self { Image { w, h, data: vec![0; w as usize * h as usize * 4], opaque: true } }

    pub fn blit(&mut self, src: &Image, dx: i32, dy: i32) {
        let (x0, x1) = (dx.max(0), dx.saturating_add(src.w).min(self.w));
        let (y0, y1) = (dy.max(0), dy.saturating_add(src.h).min(self.h));
        if x0 >= x1 { return; }
        for y in y0..y1 {
            let n = (x1 - x0) as usize * 4;
            let s = ((y - dy) as usize * src.w as usize + (x0 - dx) as usize) * 4;
            let d = (y as usize * self.w as usize + x0 as usize) * 4;
            let (s, d) = (&src.data[s..s + n], &mut self.data[d..d + n]);
            if src.opaque { d.copy_from_slice(s); d.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255); continue; }
            for (s, d) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                let inv = 255 - s[3] as u32;
                if inv == 0 { d.copy_from_slice(s); continue; }
                for i in 0..4 { d[i] = (s[i] as u32 + (d[i] as u32 * inv + 127) / 255).min(255) as u8; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blends_and_clips() {
        let mut c = Image::black(2, 2);
        c.data.fill(200);
        let half = Image { w: 3, h: 1, data: vec![100, 100, 100, 128].repeat(3), opaque: false };
        c.blit(&half, -1, 1);
        assert_eq!(&c.data[..8], &[200; 8]);
        assert_eq!(&c.data[8..11], &[200; 3]); // 100 + 200 * 127/255
        c.blit(&half, 5, 5);
        c.blit(&half, i32::MAX, 0);
    }
    #[test]
    fn later_region_entries_win() {
        let r = [(true, Rect { x: 0, y: 0, w: 10, h: 10 }), (false, Rect { x: 0, y: 0, w: 5, h: 5 })];
        assert!(!region_contains(&r, 1.0, 1.0));
        assert!(region_contains(&r, 7.0, 7.0));
        assert!(!region_contains(&[], 0.0, 0.0));
    }
}
