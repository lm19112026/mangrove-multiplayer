//! Quantisation of world values onto the wire types.
//!
//! World values are in metres unless stated otherwise. Conversions go through
//! f64 so the rounding is exact for every f32 input in range; the f32-only
//! arithmetic loses up to a full millimetre near the range edges.

use std::f32::consts::{PI, TAU};

/// Position in metres to millimetres on the wire. Range ±2,147 km.
pub fn pos_to_i32(v: f32) -> i32 {
    let scaled = (v as f64 * 1000.0).round();
    scaled.clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

/// Millimetres on the wire back to metres.
pub fn pos_from_i32(v: i32) -> f32 {
    v as f32 / 1000.0
}

/// Heading in radians [-PI, PI) to u16; 0..65535 covers one turn.
/// Wraps: one full turn maps to 0.
pub fn heading_to_u16(rad: f32) -> u16 {
    let wrapped = (rad as f64).rem_euclid(TAU as f64);
    let scaled = wrapped * 65536.0 / (TAU as f64);
    // scaled is in [0, 65536]; a value that rounds to 65536 wraps to 0.
    (scaled.round() as u32) as u16
}

/// u16 heading back to radians in [-PI, PI).
pub fn heading_from_u16(v: u16) -> f32 {
    let h = v as f64 * (TAU as f64) / 65536.0;
    let h = h as f32;
    if h >= PI { h - TAU } else { h }
}

/// Velocity in m/s to cm/s on the wire, clamped to ±327.67 m/s.
///
/// The i16 range is asymmetric: the negative clamp floor is `i16::MIN`
/// (-327.68 m/s), one cm/s below the positive ceiling.
pub fn vel_to_i16(v: f32) -> i16 {
    let scaled = (v as f64 * 100.0).round();
    scaled.clamp(i16::MIN as f64, i16::MAX as f64) as i16
}

/// cm/s on the wire back to m/s.
pub fn vel_from_i16(v: i16) -> f32 {
    v as f32 / 100.0
}

/// Move-blend ratio 0.0..=3.0 to u8 with step 3/255.
pub fn blend_to_u8(v: f32) -> u8 {
    let scaled = (v as f64 / 3.0 * 255.0).round();
    scaled.clamp(0.0, 255.0) as u8
}

/// u8 move-blend back to the ratio.
pub fn blend_from_u8(v: u8) -> f32 {
    v as f32 * 3.0 / 255.0
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn pos_round_trip_within_half_mm() {
        for i in 0..1000 {
            let v = (-5000.0_f64 + i as f64 * (10000.0 / 999.0)) as f32;
            let back = pos_from_i32(pos_to_i32(v));
            let err = (back - v).abs();
            assert!(err <= 0.0005, "v = {v}: error {err} > 0.0005 m");
        }
    }

    #[test]
    fn heading_round_trip() {
        for i in 0..360 {
            let h = -PI + i as f32 * (TAU / 360.0);
            let back = heading_from_u16(heading_to_u16(h));
            let diff = (back - h).rem_euclid(TAU);
            let diff = diff.min(TAU - diff);
            assert!(
                diff <= TAU / 65536.0,
                "h = {h}: arc error {diff} > one step"
            );
        }
    }

    #[test]
    fn heading_wraps() {
        assert_eq!(heading_to_u16(PI), heading_to_u16(-PI));
        assert_eq!(heading_to_u16(0.0), heading_to_u16(TAU));
    }

    #[test]
    fn vel_clamps() {
        assert_eq!(vel_to_i16(1000.0), i16::MAX);
        // Documented choice: the negative side clamps to i16::MIN.
        assert_eq!(vel_to_i16(-1000.0), i16::MIN);
        assert_eq!(vel_to_i16(0.0), 0);
        assert_eq!(vel_from_i16(i16::MAX), 327.67);
    }

    #[test]
    fn blend_round_trip() {
        for i in 0..=300 {
            let v = i as f32 * 3.0 / 300.0;
            let back = blend_from_u8(blend_to_u8(v));
            let err = (back - v).abs();
            assert!(err <= 3.0 / 255.0 / 2.0 + 1e-6, "v = {v}: error {err}");
        }
    }
}
