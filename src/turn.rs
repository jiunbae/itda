//! Copying a display's pixels to where they are on the desktop (dxgi.rs). Windows hands over
//! a rotated display's picture as the panel has it, not turned, and says what changed in
//! those coordinates too.

/// How far the picture is turned clockwise from the panel's own pixels to the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

/// A display's own picture: `w`×`h` pixels, a row every `pitch`.
pub struct Panel<'a> {
    pub px: &'a [u32],
    pub pitch: usize,
    pub w: i32,
    pub h: i32,
    pub turn: Turn,
}

/// Left, top, right, bottom (the last two not included).
pub type Rect = [i32; 4];

/// Rows and columns are visited in blocks this big: across a turned picture each next pixel is
/// a row away, and a block's rows stay in the processor's cache.
const BLOCK: i32 = 32;

impl Panel<'_> {
    /// Its size on the desktop.
    pub fn size(&self) -> (i32, i32) {
        match self.turn {
            Turn::None | Turn::Half => (self.w, self.h),
            Turn::Quarter | Turn::ThreeQuarters => (self.h, self.w),
        }
    }

    /// Where a rectangle of the panel is on the display as it's seen.
    fn seen(&self, [l, t, r, b]: Rect) -> Rect {
        match self.turn {
            Turn::None => [l, t, r, b],
            Turn::Quarter => [self.h - b, l, self.h - t, r],
            Turn::Half => [self.w - r, self.h - b, self.w - l, self.h - t],
            Turn::ThreeQuarters => [t, self.w - r, b, self.w - l],
        }
    }

    /// Copy the panel's rectangle `r` into `dst`, `w`×`h` 0x00RRGGBB pixels, in which the
    /// display's top left corner is at `at`. What falls outside either is left out.
    pub fn copy(&self, r: Rect, dst: &mut [u32], w: usize, h: usize, at: (i32, i32)) {
        let r = [r[0].max(0), r[1].max(0), r[2].min(self.w), r[3].min(self.h)];
        if r[0] >= r[2] || r[1] >= r[3] {
            return;
        }
        let [l, t, rt, b] = self.seen(r);
        let (x0, x1) = (l.max(-at.0), rt.min(w as i32 - at.0));
        let (y0, y1) = (t.max(-at.1), b.min(h as i32 - at.1));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let row = |y: i32| (y + at.1) as usize * w;
        // Seen pixel (x, y) is `first + x * across + y * down` in the panel's.
        let (pitch, pw, ph) = (self.pitch as isize, self.w as isize, self.h as isize);
        let (first, across, down) = match self.turn {
            Turn::None => {
                for y in y0..y1 {
                    let s = &self.px[y as usize * self.pitch + x0 as usize..][..(x1 - x0) as usize];
                    let o = row(y) + (x0 + at.0) as usize;
                    for (d, p) in dst[o..o + s.len()].iter_mut().zip(s) {
                        *d = p & 0x00ff_ffff;
                    }
                }
                return;
            }
            Turn::Quarter => ((ph - 1) * pitch, -pitch, 1),
            Turn::Half => ((ph - 1) * pitch + pw - 1, -1, -pitch),
            Turn::ThreeQuarters => (pw - 1, pitch, -1),
        };
        for by in (y0..y1).step_by(BLOCK as usize) {
            for bx in (x0..x1).step_by(BLOCK as usize) {
                let bx1 = (bx + BLOCK).min(x1);
                for y in by..(by + BLOCK).min(y1) {
                    let o = row(y) + (bx + at.0) as usize;
                    let mut s = first + bx as isize * across + y as isize * down;
                    for d in &mut dst[o..o + (bx1 - bx) as usize] {
                        *d = self.px[s as usize] & 0x00ff_ffff;
                        s += across;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TURNS: [Turn; 4] = [Turn::None, Turn::Quarter, Turn::Half, Turn::ThreeQuarters];

    /// A 3×2 panel with a pixel of padding a row, and how each turn looks.
    #[test]
    fn each_turn_reads_as_it_is_seen() {
        let px = [0xff00_0001, 2, 3, 99, 4, 5, 6, 99];
        let looks: [(&[u32], (i32, i32)); 4] = [
            (&[1, 2, 3, 4, 5, 6], (3, 2)),
            (&[4, 1, 5, 2, 6, 3], (2, 3)), // clockwise: the left edge is at the top
            (&[6, 5, 4, 3, 2, 1], (3, 2)),
            (&[3, 6, 2, 5, 1, 4], (2, 3)),
        ];
        for (turn, (want, size)) in TURNS.into_iter().zip(looks) {
            let p = Panel { px: &px, pitch: 4, w: 3, h: 2, turn };
            assert_eq!(p.size(), size, "{turn:?}");
            let mut got = vec![0; 6];
            p.copy([0, 0, 3, 2], &mut got, size.0 as usize, size.1 as usize, (0, 0));
            assert_eq!(got, want, "{turn:?}");
        }
    }

    /// Part of a panel changes the same pixels as all of it would, and only those: next to
    /// other displays, over a block's edge, and past the edges of the picture.
    #[test]
    fn a_part_lands_where_the_whole_does() {
        let (w, h, pitch) = (100, 70, 104);
        let px: Vec<u32> = (0..pitch as u32 * h as u32).collect();
        for turn in TURNS {
            let p = Panel { px: &px, pitch, w, h, turn };
            for (dw, dh, at) in [(180, 160, (40, 30)), (60, 50, (-20, -10)), (50, 40, (-90, 25))] {
                let mut whole = vec![u32::MAX; dw * dh];
                p.copy([0, 0, w, h], &mut whole, dw, dh, at);
                for r in [[0, 0, w, h], [5, 60, 41, 70], [31, 0, 33, 1], [-7, 50, 500, 500], [20, 20, 20, 30]] {
                    let mut part = vec![u32::MAX; dw * dh];
                    p.copy(r, &mut part, dw, dh, at);
                    let inside = |v: u32| {
                        let (x, y) = ((v as usize % pitch) as i32, (v as usize / pitch) as i32);
                        v != u32::MAX && x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
                    };
                    for (i, (&a, &b)) in whole.iter().zip(&part).enumerate() {
                        assert_eq!(b, if inside(a) { a } else { u32::MAX }, "{turn:?} {r:?} at {at:?}, pixel {i}");
                    }
                }
            }
        }
    }
}
