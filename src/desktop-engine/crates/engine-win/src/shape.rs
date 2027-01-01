//! Pure window-shape geometry: normalized polygon rings, corner clamping,
//! and shape-to-shape morphing. Shared by the Win32 region builder, the
//! acrylic clip, and the window-shape animation stepper.

use crate::WindowShape;

/// Perimeter sample count used when morphing between two shapes.
pub const MORPH_POINTS: usize = 96;
const ARC_SEGMENTS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Corners {
    pub top_left: f32,
    pub top_right: f32,
    pub bottom_right: f32,
    pub bottom_left: f32,
}

impl Corners {
    pub fn uniform(r: f32) -> Self {
        Self { top_left: r, top_right: r, bottom_right: r, bottom_left: r }
    }
}

/// Scale all four radii down together so adjacent corners never overlap
/// on any edge. Negative radii become 0.
pub fn clamp_corners(width: f32, height: f32, c: Corners) -> Corners {
    let mut c = Corners {
        top_left: c.top_left.max(0.0),
        top_right: c.top_right.max(0.0),
        bottom_right: c.bottom_right.max(0.0),
        bottom_left: c.bottom_left.max(0.0),
    };
    if width <= 0.0 || height <= 0.0 {
        return Corners::uniform(0.0);
    }
    let mut scale = 1.0f32;
    let limits = [
        (c.top_left + c.top_right, width),
        (c.bottom_left + c.bottom_right, width),
        (c.top_left + c.bottom_left, height),
        (c.top_right + c.bottom_right, height),
    ];
    for (sum, max) in limits {
        if sum > max && sum > 0.0 {
            scale = scale.min(max / sum);
        }
    }
    c.top_left *= scale;
    c.top_right *= scale;
    c.bottom_right *= scale;
    c.bottom_left *= scale;
    c
}

/// Clockwise point ring (normalized 0..=1) for a box with four independent
/// corner radii given in pixels. Starts on the top edge just right of the
/// top-left corner arc.
pub fn corners_polygon(width: f32, height: f32, corners: Corners) -> Vec<(f32, f32)> {
    if width <= 0.0 || height <= 0.0 {
        return vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
    }
    let c = clamp_corners(width, height, corners);
    let norm = |x: f32, y: f32| (x / width, y / height);
    let mut pts = Vec::with_capacity(4 * (ARC_SEGMENTS + 2));
    let arc = |pts: &mut Vec<(f32, f32)>, cx: f32, cy: f32, r: f32, start: f32, sweep: f32| {
        let segs = if r < 0.05 { 0 } else { ARC_SEGMENTS };
        for i in 1..=segs {
            let a = start + sweep * (i as f32 / segs as f32);
            pts.push(norm(cx + r * a.cos(), cy + r * a.sin()));
        }
    };
    let half_pi = std::f32::consts::FRAC_PI_2;
    pts.push(norm(c.top_left, 0.0));
    pts.push(norm(width - c.top_right, 0.0));
    arc(&mut pts, width - c.top_right, c.top_right, c.top_right, -half_pi, half_pi);
    pts.push(norm(width, height - c.bottom_right));
    arc(&mut pts, width - c.bottom_right, height - c.bottom_right, c.bottom_right, 0.0, half_pi);
    pts.push(norm(width - c.bottom_left, height));
    arc(&mut pts, c.bottom_left, height - c.bottom_left, c.bottom_left, half_pi, half_pi);
    pts.push(norm(0.0, c.top_left));
    arc(&mut pts, c.top_left, c.top_left, c.top_left, std::f32::consts::PI, half_pi);
    pts
}

/// Normalized clockwise polygon ring for any window shape, or `None` for a
/// degenerate custom polygon (< 3 points). Radii are in pixels of `width`/`height`.
pub fn shape_polygon(shape: &WindowShape, width: u32, height: u32) -> Option<Vec<(f32, f32)>> {
    let (w, h) = (width as f32, height as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    match shape {
        WindowShape::Rectangle => Some(vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]),
        WindowShape::Rounded { radius } => Some(corners_polygon(w, h, Corners::uniform(*radius))),
        WindowShape::Corners { top_left, top_right, bottom_right, bottom_left } => {
            Some(corners_polygon(w, h, Corners {
                top_left: *top_left,
                top_right: *top_right,
                bottom_right: *bottom_right,
                bottom_left: *bottom_left,
            }))
        }
        WindowShape::Ellipse => {
            let mut pts = Vec::with_capacity(64);
            let start = 5.0 * std::f32::consts::PI / 4.0;
            for i in 0..64 {
                let a = start + (i as f32 / 64.0) * 2.0 * std::f32::consts::PI;
                pts.push((0.5 + 0.5 * a.cos(), 0.5 + 0.5 * a.sin()));
            }
            Some(pts)
        }
        WindowShape::Custom(points) if points.len() >= 3 => Some(points.clone()),
        _ => None,
    }
}

/// Resample a closed ring to `count` points evenly spaced by arc length.
pub fn resample_polygon(points: &[(f32, f32)], count: usize) -> Vec<(f32, f32)> {
    if points.is_empty() || count == 0 {
        return Vec::new();
    }
    if points.len() < 3 {
        return vec![points[0]; count];
    }
    let mut seg_len = Vec::with_capacity(points.len());
    let mut total = 0.0f32;
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        let d = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        seg_len.push(d);
        total += d;
    }
    if total <= 1e-6 {
        return vec![points[0]; count];
    }
    let mut out = Vec::with_capacity(count);
    let mut si = 0usize;
    let mut acc = 0.0f32;
    for k in 0..count {
        let target = total * (k as f32 / count as f32);
        while si + 1 < seg_len.len() && acc + seg_len[si] < target {
            acc += seg_len[si];
            si += 1;
        }
        let a = points[si];
        let b = points[(si + 1) % points.len()];
        let f = if seg_len[si] > 1e-6 {
            ((target - acc) / seg_len[si]).clamp(0.0, 1.0)
        } else {
            0.0
        };
        out.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
    }
    out
}

/// Cyclic shift of `b` that minimizes squared distance to `a`, so morphing
/// custom outlines does not twist.
fn best_rotation(a: &[(f32, f32)], b: &[(f32, f32)]) -> usize {
    let n = a.len();
    if n == 0 || b.len() != n {
        return 0;
    }
    let mut best = 0;
    let mut best_cost = f32::INFINITY;
    for shift in 0..n {
        let mut cost = 0.0f32;
        for i in 0..n {
            let p = a[i];
            let q = b[(i + shift) % n];
            cost += (p.0 - q.0).powi(2) + (p.1 - q.1).powi(2);
            if cost > best_cost {
                break;
            }
        }
        if cost < best_cost {
            best_cost = cost;
            best = shift;
        }
    }
    best
}

/// Interpolate between any two shapes at `t` (0..=1) as a `Custom` polygon ring.
pub fn morph_shapes(
    from: &WindowShape,
    to: &WindowShape,
    t: f32,
    width: u32,
    height: u32,
) -> Option<WindowShape> {
    let a = resample_polygon(&shape_polygon(from, width, height)?, MORPH_POINTS);
    let b_raw = resample_polygon(&shape_polygon(to, width, height)?, MORPH_POINTS);
    if a.len() != MORPH_POINTS || b_raw.len() != MORPH_POINTS {
        return None;
    }
    let shift = best_rotation(&a, &b_raw);
    let t = t.clamp(0.0, 1.0);
    let pts = a
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let q = b_raw[(i + shift) % MORPH_POINTS];
            (p.0 + (q.0 - p.0) * t, p.1 + (q.1 - p.1) * t)
        })
        .collect();
    Some(WindowShape::Custom(pts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_corners_shrinks_overlapping_radii() {
        let c = clamp_corners(100.0, 60.0, Corners {
            top_left: 50.0, top_right: 50.0, bottom_right: 10.0, bottom_left: 10.0,
        });
        assert!((c.top_left + c.top_right) - 100.0 <= 1e-4);
        assert!((c.top_left + c.bottom_left) - 60.0 <= 1e-4);
        assert!(c.top_left >= 0.0 && c.bottom_right >= 0.0);
    }

    #[test]
    fn rounded_matches_uniform_corners() {
        let a = shape_polygon(&WindowShape::Rounded { radius: 14.0 }, 300, 200);
        let b = shape_polygon(&WindowShape::Corners {
            top_left: 14.0, top_right: 14.0, bottom_right: 14.0, bottom_left: 14.0,
        }, 300, 200);
        assert_eq!(a, b);
    }

    #[test]
    fn corners_polygon_stays_in_bounds() {
        let pts = corners_polygon(300.0, 200.0, Corners {
            top_left: 40.0, top_right: 0.0, bottom_right: 40.0, bottom_left: 0.0,
        });
        assert!(pts.len() >= 20);
        for (x, y) in pts {
            assert!((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y));
        }
    }

    #[test]
    fn morph_endpoints_approximate_source_and_target() {
        let from = WindowShape::Rectangle;
        let to = WindowShape::Ellipse;
        let start = morph_shapes(&from, &to, 0.0, 400, 300).unwrap();
        let end = morph_shapes(&from, &to, 1.0, 400, 300).unwrap();
        let a = resample_polygon(&shape_polygon(&from, 400, 300).unwrap(), MORPH_POINTS);
        let b = resample_polygon(&shape_polygon(&to, 400, 300).unwrap(), MORPH_POINTS);
        let shift = best_rotation(&a, &b);
        match (start, end) {
            (WindowShape::Custom(s), WindowShape::Custom(e)) => {
                assert_eq!(s.len(), MORPH_POINTS);
                for i in 0..MORPH_POINTS {
                    assert!((s[i].0 - a[i].0).abs() < 1e-4 && (s[i].1 - a[i].1).abs() < 1e-4);
                    assert!((e[i].0 - b[(i + shift) % MORPH_POINTS].0).abs() < 1e-4);
                }
            }
            _ => panic!("expected custom polygons"),
        }
    }

    #[test]
    fn shape_polygon_ignores_degenerate_custom() {
        assert_eq!(shape_polygon(&WindowShape::Custom(vec![(0.0, 0.0)]), 200, 100), None);
    }
}
