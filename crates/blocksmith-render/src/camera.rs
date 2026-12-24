//! Camera viewpoint for a render: a block position plus yaw/pitch.
//!
//! Convention (matching typical first-person controls):
//! - `yaw_degrees = 0` faces −Z; yaw increases counter-clockwise seen
//!   from above, so 90 faces −X, 180 faces +Z, 270 faces +X.
//! - `pitch_degrees` is elevation of the view direction: positive
//!   looks up, negative looks down. Range `[−90, 90]`.

/// A viewpoint in block coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraSpec {
    /// Camera position `[x, y, z]` in block coordinates.
    pub position: [i32; 3],
    /// Horizontal rotation in degrees (any finite value; normalised).
    pub yaw_degrees: f64,
    /// Vertical rotation in degrees, `[-90, 90]`.
    pub pitch_degrees: f64,
}

impl CameraSpec {
    pub fn new(position: [i32; 3], yaw_degrees: f64, pitch_degrees: f64) -> Self {
        CameraSpec {
            position,
            yaw_degrees,
            pitch_degrees,
        }
    }

    /// Validate the spec (called by every entry point).
    pub fn validate(&self) -> Result<(), String> {
        if !self.yaw_degrees.is_finite() || !self.pitch_degrees.is_finite() {
            return Err("yaw and pitch must be finite numbers".to_string());
        }
        if !(-90.0..=90.0).contains(&self.pitch_degrees) {
            return Err(format!(
                "pitch must be in [-90, 90] degrees, got {}",
                self.pitch_degrees
            ));
        }
        Ok(())
    }

    /// Unit view direction for the yaw/pitch convention documented above.
    pub fn forward(&self) -> [f64; 3] {
        let yaw = self.yaw_degrees.to_radians();
        let pitch = self.pitch_degrees.to_radians();
        let (sy, cy, sp, cp) = (yaw.sin(), yaw.cos(), pitch.sin(), pitch.cos());
        [-sy * cp, sp, -cy * cp]
    }

    /// A point one unit in front of the camera (the look-at target).
    pub fn target(&self) -> [f64; 3] {
        let f = self.forward();
        [
            self.position[0] as f64 + f[0],
            self.position[1] as f64 + f[1],
            self.position[2] as f64 + f[2],
        ]
    }

    /// Camera position as float coordinates.
    pub fn position_f64(&self) -> [f64; 3] {
        [
            self.position[0] as f64,
            self.position[1] as f64,
            self.position[2] as f64,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: [f64; 3], b: [f64; 3]) {
        for i in 0..3 {
            assert!((a[i] - b[i]).abs() < 1e-9, "{a:?} != {b:?}");
        }
    }

    #[test]
    fn yaw_zero_faces_negative_z_and_rotates_counter_clockwise() {
        approx(
            CameraSpec::new([0, 0, 0], 0.0, 0.0).forward(),
            [0.0, 0.0, -1.0],
        );
        approx(
            CameraSpec::new([0, 0, 0], 90.0, 0.0).forward(),
            [-1.0, 0.0, 0.0],
        );
        approx(
            CameraSpec::new([0, 0, 0], 180.0, 0.0).forward(),
            [0.0, 0.0, 1.0],
        );
        approx(
            CameraSpec::new([0, 0, 0], 270.0, 0.0).forward(),
            [1.0, 0.0, 0.0],
        );
        // Full turns are equivalent.
        approx(
            CameraSpec::new([0, 0, 0], 360.0, 0.0).forward(),
            [0.0, 0.0, -1.0],
        );
    }

    #[test]
    fn pitch_positive_looks_up() {
        approx(
            CameraSpec::new([0, 0, 0], 0.0, 90.0).forward(),
            [0.0, 1.0, 0.0],
        );
        approx(
            CameraSpec::new([0, 0, 0], 0.0, -90.0).forward(),
            [0.0, -1.0, 0.0],
        );
        let d = CameraSpec::new([5, 6, 7], 45.0, 0.0);
        let t = d.target();
        assert!(t[0] < 5.0 && t[2] < 7.0 && (t[1] - 6.0).abs() < 1e-9);
    }

    #[test]
    fn validation_rejects_bad_pitch_and_non_finite() {
        assert!(CameraSpec::new([0, 0, 0], 0.0, 91.0).validate().is_err());
        assert!(CameraSpec::new([0, 0, 0], f64::NAN, 0.0)
            .validate()
            .is_err());
        assert!(CameraSpec::new([0, 0, 0], 720.0, -90.0).validate().is_ok());
    }
}
