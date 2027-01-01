//! The camera a frame was drawn with, as matrices: what stands still in the
//! world is found again in the frame before.
//!
//! After Hustler's `engine/camera.rs` (GPL-3.0-or-later), itself after larp.
//! Matrices are for row vectors, multiplied from the left, without the jitter.

/// What the title keeps of one camera.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    /// Its axes in the world: right, up and back; then where it is.
    pub axes: [[f32; 4]; 4],
    pub near: f32,
    pub far: f32,
    /// Vertical field of view, in degrees.
    pub angle: f32,
    /// Width by height.
    pub aspect: f32,
}

pub(super) type Matrix = [[f64; 4]; 4];
type Row = [f64; 3];

/// The one and then the other.
fn then(a: &Matrix, b: &Matrix) -> Matrix {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum()))
}

pub(super) fn single(m: &Matrix) -> [[f32; 4]; 4] {
    m.map(|row| row.map(|v| v as f32))
}

fn dot(a: Row, b: Row) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn axis(row: [f32; 4]) -> Row {
    [row[0], row[1], row[2]].map(f64::from)
}

/// From the world to before the eye and onto the picture, and back.
pub(super) struct Ways {
    from_world: Matrix,
    to_world: Matrix,
    pub(super) to_clip: Matrix,
    pub(super) from_clip: Matrix,
}

impl Ways {
    /// From this picture into `other`: where that shows what stands still.
    pub(super) fn onto(&self, other: &Ways) -> Matrix {
        // Both eyes first: they are close to each other and far from the
        // world's middle.
        then(&then(&self.from_clip, &then(&self.to_world, &other.from_world)), &other.to_clip)
    }
}

/// Single-precision camera matrices and world basis axes for DLSS Ray Reconstruction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrices {
    pub world_to_view: [[f32; 4]; 4],
    pub view_to_clip: [[f32; 4]; 4],
    pub right: [f32; 3],
    pub up: [f32; 3],
    pub back: [f32; 3],
    pub scale_x: f32,
    pub scale_y: f32,
    pub depth_scale: f32,
    pub depth_bias: f32,
}

impl Camera {
    /// Camera matrices and view-ray basis axes in the title's right-handed
    /// world/clip convention (unjittered, row vectors multiplied from the left).
    pub fn matrices(&self, near_is_one: bool) -> Matrices {
        let ways = self.ways(near_is_one);
        let row3 = |r: [f32; 4]| [r[0], r[1], r[2]];
        Matrices {
            world_to_view: single(&ways.from_world),
            view_to_clip: single(&ways.to_clip),
            right: row3(self.axes[0]),
            up: row3(self.axes[1]),
            back: row3(self.axes[2]),
            scale_x: ways.to_clip[0][0] as f32,
            scale_y: ways.to_clip[1][1] as f32,
            depth_scale: ways.to_clip[3][2] as f32,
            depth_bias: ways.to_clip[2][2] as f32,
        }
    }

    /// Whether this is a camera, and the one an upscaler was told of: `planes`
    /// in either order, `fov` vertical in radians.
    pub fn is_of(&self, planes: [f32; 2], fov: f32) -> bool {
        let rows = self.axes.map(axis);
        let [right, up, back, _] = rows;
        let unit = |a: Row| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: Row, b: Row| dot(a, b).abs() < 0.02;
        let axes = rows.iter().flatten().all(|v| v.is_finite())
            && [right, up, back].into_iter().all(unit)
            && square(right, up)
            && square(up, back)
            && square(back, right);
        let (near, far) = (self.near.min(self.far), self.near.max(self.far));
        let own = self.angle.to_radians();
        let lens = near > 0.0 && far > near && far.is_finite() && own > 0.01 && own < 3.1 && self.aspect > 0.1 && self.aspect < 10.0;
        let same = |a: f32, b: f32| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        axes && lens && same(near, planes[0].min(planes[1])) && same(far, planes[0].max(planes[1])) && same(own, fov)
    }

    /// Its matrices, for a camera [`Camera::is_of`] accepted.
    pub(super) fn ways(&self, near_is_one: bool) -> Ways {
        let [right, up, back, at] = self.axes.map(axis);
        let (near, far) = (f64::from(self.near.min(self.far)), f64::from(self.near.max(self.far)));
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        let row = |r: Row, w: f64| [r[0], r[1], r[2], w];
        let to_world = [row(right, 0.0), row(up, 0.0), row(back, 0.0), row(at, 1.0)];
        let high = 1.0 / (f64::from(self.angle).to_radians() / 2.0).tan();
        let wide = high / f64::from(self.aspect);
        let (a, b) = if near_is_one { (near / (far - near), near * far / (far - near)) } else { (far / (near - far), near * far / (near - far)) };
        let to_clip = [[wide, 0.0, 0.0, 0.0], [0.0, high, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / wide, 0.0, 0.0, 0.0], [0.0, 1.0 / high, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Ways { from_world, to_world, to_clip, from_clip }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Looks along x, a little above the ground, far from the world's middle.
    pub(in crate::framegen) fn camera() -> Camera {
        Camera {
            axes: [[0.0, -1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [-1.0, 0.0, 0.0, 0.0], [5000.0, -7000.0, 2.0, 1.0]],
            near: 0.15,
            far: 10000.0,
            angle: 50.0,
            aspect: 16.0 / 9.0,
        }
    }

    fn through(m: &Matrix, p: [f64; 4]) -> [f64; 4] {
        std::array::from_fn(|j| (0..4).map(|i| p[i] * m[i][j]).sum())
    }

    fn shown(ways: &Ways, p: [f64; 4]) -> [f64; 3] {
        let c = through(&ways.to_clip, through(&ways.from_world, p));
        [c[0] / c[3], c[1] / c[3], c[2] / c[3]]
    }

    #[test]
    fn a_place_ahead_is_in_the_middle_and_near_is_one() {
        let ways = camera().ways(true);
        let [x, y, _] = shown(&ways, [5020.0, -7000.0, 2.0, 1.0]);
        assert!(x.abs() < 1e-6 && y.abs() < 1e-6);
        assert!((shown(&ways, [5000.15, -7000.0, 2.0, 1.0])[2] - 1.0).abs() < 1e-3);
        assert!(shown(&ways, [15000.0, -7000.0, 2.0, 1.0])[2].abs() < 1e-6);
        // To the right (minus y) is right on the picture, and up is up.
        let [x, y, _] = shown(&ways, [5020.0, -7001.0, 3.0, 1.0]);
        assert!(x > 0.0 && y > 0.0);
    }

    #[test]
    fn what_stands_still_is_found_in_the_picture_before() {
        let now = camera();
        let (s, c) = 0.03f32.sin_cos();
        let before = Camera { axes: [[-s, -c, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [-c, s, 0.0, 0.0], [4999.5, -6999.875, 2.0, 1.0]], ..now };
        for near_is_one in [true, false] {
            let (here, there) = (now.ways(near_is_one), before.ways(near_is_one));
            for place in [[5010.0, -7001.0, 1.0, 1.0], [5200.0, -6950.0, 30.0, 1.0]] {
                let p = shown(&here, place);
                let c = through(&here.onto(&there), [p[0], p[1], p[2], 1.0]);
                let want = shown(&there, place);
                assert!((0..3).all(|n| (c[n] / c[3] - want[n]).abs() < 1e-9), "{c:?} {want:?}");
            }
        }
    }

    #[test]
    fn another_camera_is_not_taken() {
        let (planes, fov) = ([10000.0, 0.15], 50f32.to_radians());
        assert!(camera().is_of(planes, fov) && camera().is_of([0.15, 10000.0], fov));
        assert!(!camera().is_of([5000.0, 0.15], fov) && !camera().is_of(planes, 1.2));
        assert!(!camera().is_of([f32::NAN; 2], fov) && !camera().is_of(planes, f32::NAN));
        let with = |n: usize, row: [f32; 4]| {
            let mut c = camera();
            c.axes[n] = row;
            c.is_of(planes, fov)
        };
        assert!(!with(0, [0.0, -2.0, 0.0, 0.0]) && !with(1, [-1.0, 0.0, 0.0, 0.0]) && !with(3, [f32::INFINITY, 0.0, 0.0, 1.0]));
        assert!(!Camera { aspect: f32::NAN, ..camera() }.is_of(planes, fov) && !Camera { near: 0.0, ..camera() }.is_of([0.0, 10000.0], fov));
    }

    #[test]
    fn matrices_match_world_to_view_clip_and_depth_reconstruction() {
        let cam = camera();
        let m = cam.matrices(true);
        assert_eq!(m.right, [0.0, -1.0, 0.0]);
        assert_eq!(m.up, [0.0, 0.0, 1.0]);
        assert_eq!(m.back, [-1.0, 0.0, 0.0]);
        assert!(m.scale_x > 0.0 && m.scale_y > 0.0);
        assert_eq!(m.view_to_clip[2][3], -1.0);
        assert_eq!(m.view_to_clip[3][3], 0.0);
        // Eye transforms to camera-space origin.
        let eye = [5000.0f32, -7000.0, 2.0, 1.0];
        let at: [f32; 4] = std::array::from_fn(|c| (0..4).map(|r| eye[r] * m.world_to_view[r][c]).sum());
        assert!(at[..3].iter().all(|v| v.abs() < 1e-3), "{at:?}");
        // Inverted-depth linear z reconstruction: z = depth_scale / (d + depth_bias).
        let ways = cam.ways(true);
        let d = shown(&ways, [5020.0, -7000.0, 2.0, 1.0])[2] as f32;
        let z = m.depth_scale / (d + m.depth_bias);
        assert!((z - 20.0).abs() < 1e-2, "z={z} d={d}");
    }
}
