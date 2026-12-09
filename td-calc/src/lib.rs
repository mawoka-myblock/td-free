#![no_std]

#[cfg(any(test, feature = "std"))]
extern crate std;

#[cfg(feature = "defmt")]
use defmt::Format;
use serde::{Deserialize, Serialize};

pub mod calibration;
pub mod median_buffer;
pub mod optics;

#[cfg(any(test, feature = "std"))]
pub mod log_parser;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct RGBMultipliers {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub brightness: f32,
    pub td_reference: f32, // TD value at calibration time
    pub reference_r: u8,   // Reference red value (0-255)
    pub reference_g: u8,   // Reference green value (0-255)
    pub reference_b: u8,   // Reference blue value (0-255)
}

impl Default for RGBMultipliers {
    fn default() -> Self {
        Self {
            red: 1.0,
            green: 1.0,
            blue: 1.0,
            brightness: 1.0,
            td_reference: 50.0,
            reference_r: 127,
            reference_g: 127,
            reference_b: 127,
        }
    }
}

/// Per-channel dark reference (ambient-corrected counts) measured with an
/// opaque filament inserted. Compensates light leaking around the
/// filament through the slot gap, which would otherwise be interpreted
/// as transmission. All zeros = no black reference (disabled).
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct BlackReference {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl Default for BlackReference {
    fn default() -> Self {
        Self {
            r: 0.0,
            g: 0.0,
            b: 0.0,
        }
    }
}

impl BlackReference {
    pub fn is_enabled(&self) -> bool {
        self.r > 0.0 || self.g > 0.0 || self.b > 0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct AlgoAdjustment {
    pub b: f32,
    pub m: f32,
    pub threshold: f32,
    /// Per-channel weights for the td calculation.
    pub wr: f32,
    pub wg: f32,
    pub wb: f32,
}

impl Default for AlgoAdjustment {
    fn default() -> Self {
        Self {
            b: 0.0,
            m: 1.0,
            threshold: 0.9,
            wr: 1.0,
            wg: 1.0,
            wb: 1.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;
    use crate::calibration::{CalibrationCommand, auto_calibrate_spectral, calculate_rgb_distance};
    use crate::log_parser::{SampleAggregation, parse_logged_data};
    use crate::optics::{
         evaluate_measurement, td_from_transmittance, transmittance, update_detection,
    };

    const LOGGED_DATA: &str = include_str!("../testdata/logged_data.txt");

    #[test]
    fn parses_all_six_filaments_and_detection_cycles() {
        let ds = parse_logged_data(LOGGED_DATA);
        assert_eq!(ds.sessions.len(), 6);
        assert_eq!(ds.detection_cycles.len(), 2);

        let names: Vec<&str> = ds
            .sessions
            .iter()
            .map(|s| s.ground_truth.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["RED", "Teal", "Lime", "Yellow", "Magenta", "Black"]
        );

        for session in &ds.sessions {
            assert_eq!(
                session.sweeps.len(),
                2,
                "Expected 2 sweeps for {}",
                session.ground_truth.name
            );
        }
    }

    #[test]
    fn detection_triggers_after_two_consecutive_blocked_cycles() {
        let ds = parse_logged_data(LOGGED_DATA);
        let mut baselines = ds.baselines;
        let mut streak = 0u32;

        for cycle in &ds.detection_cycles {
            let net = cycle.detect_white - cycle.off_white;
            let (inserted, _) = update_detection(net, &mut baselines, 0.9);
            if inserted {
                streak += 1;
            } else {
                streak = 0;
            }
        }
        assert_eq!(streak, 2, "Expected 2 consecutive insertion detections");
    }

    #[test]
    fn td_values_match_ground_truth_and_order_correctly() {
        let ds = parse_logged_data(LOGGED_DATA);
        let algo = AlgoAdjustment::default();
        let mult = RGBMultipliers::default();
        let black = BlackReference::default();

        let mut sq_err_sum = 0.0f32;
        let mut count = 0usize;

        for session in &ds.sessions {
            let readings = session
                .combined_spectral_readings(255, SampleAggregation::SettledMedian)
                .expect("readings at 255");
            let res = evaluate_measurement(&readings, &session.baselines, &black, &algo, &mult);

            if let Some(expected_td) = session.ground_truth.expected_td {
                let err = (res.td - expected_td).abs();
                assert!(
                    err <= 0.25,
                    "Filament {} TD error too large: got {:.2}, expected {:.2} (err {:.2})",
                    session.ground_truth.name,
                    res.td,
                    expected_td,
                    err
                );
                sq_err_sum += err * err;
                count += 1;
            } else if session.ground_truth.name.eq_ignore_ascii_case("black") {
                assert!(
                    res.td <= 0.2,
                    "Black TD should be very low, got {:.2}",
                    res.td
                );
            }
        }

        let rms = (sq_err_sum / count as f32).sqrt();
        assert!(rms < 0.15, "Overall TD RMS error too high: {:.3}", rms);
    }

    #[test]
    fn color_readings_match_ground_truth() {
        let ds = parse_logged_data(LOGGED_DATA);
        let algo = AlgoAdjustment::default();
        let mult = RGBMultipliers::default();
        let black = BlackReference::default();

        for session in &ds.sessions {
            let readings = session
                .combined_spectral_readings(255, SampleAggregation::SettledMedian)
                .expect("readings at 255");
            let res = evaluate_measurement(&readings, &session.baselines, &black, &algo, &mult);

            if let Some(expected_rgb) = session.ground_truth.expected_rgb {
                let dist = calculate_rgb_distance(res.rgb, expected_rgb);
                assert!(
                    dist < 50.0,
                    "Filament {} RGB {:?} (#{}) too far from expected {:?} (dist={:.1})",
                    session.ground_truth.name,
                    res.rgb,
                    res.hex_color,
                    expected_rgb,
                    dist
                );
            }
        }
    }

    #[test]
    fn sweep_to_sweep_and_level_consistency() {
        let ds = parse_logged_data(LOGGED_DATA);
        let algo = AlgoAdjustment::default();
        let mult = RGBMultipliers::default();
        let black = BlackReference::default();

        for session in &ds.sessions {
            let sw0 = session.sweeps[0]
                .spectral_readings_at_level(255, SampleAggregation::SettledMedian)
                .unwrap();
            let sw1 = session.sweeps[1]
                .spectral_readings_at_level(255, SampleAggregation::SettledMedian)
                .unwrap();

            let r0 = evaluate_measurement(&sw0, &session.baselines, &black, &algo, &mult);
            let r1 = evaluate_measurement(&sw1, &session.baselines, &black, &algo, &mult);

            let td_diff = (r0.td - r1.td).abs();
            assert!(
                td_diff < 0.10,
                "Sweep-to-sweep TD drift on {}: {:.2} vs {:.2}",
                session.ground_truth.name,
                r0.td,
                r1.td
            );

            let lvl192 = session
                .combined_spectral_readings(192, SampleAggregation::SettledMedian)
                .unwrap();
            let r192 = evaluate_measurement(&lvl192, &session.baselines, &black, &algo, &mult);
            assert!(
                (r0.td - r192.td).abs() < 0.15,
                "Level 255 vs 192 TD drift on {}: {:.2} vs {:.2}",
                session.ground_truth.name,
                r0.td,
                r192.td
            );
        }
    }

    #[test]
    fn spectral_calibration_converges_to_exact_reference_color() {
        let ds = parse_logged_data(LOGGED_DATA);
        let red_session = &ds.sessions[0];
        let readings = red_session
            .combined_spectral_readings(255, SampleAggregation::SettledMedian)
            .unwrap();
        let target = red_session.ground_truth.expected_rgb.unwrap();

        let cal = auto_calibrate_spectral(
            CalibrationCommand {
                target_r: target.0,
                target_g: target.1,
                target_b: target.2,
            },
            &readings,
            &red_session.baselines,
            1.0,
            RGBMultipliers::default(),
        )
        .unwrap();

        let res = evaluate_measurement(
            &readings,
            &red_session.baselines,
            &BlackReference::default(),
            &AlgoAdjustment::default(),
            &cal,
        );
        let dist = calculate_rgb_distance(res.rgb, target);
        assert!(dist <= 2.0, "Calibrated color should match target: got {:?} vs {:?}", res.rgb, target);

        // Ensure legacy functions remain callable and well-behaved
        let t = transmittance((188.0, 112.0, 766.0), &red_session.baselines, &BlackReference::default());
        let legacy_td = td_from_transmittance(t, (1.0, 1.0, 1.0));
        assert!(legacy_td > 0.0);
    }

    mod live {
        use super::*;
        use crate::optics::{
            ChannelBaselines, DualReading, MeasurementResult, SpectralReadings,
        };

        /// Boot baselines seen in the live serial logs (R at level 224, G/B at 255).
        fn boot(r: f32, g: f32, b: f32) -> ChannelBaselines {
            ChannelBaselines {
                dark: 10.0,
                red: r,
                green: g,
                blue: b,
                red_level: 224,
                green_level: 255,
                blue_level: 255,
                detect_level: 96,
                detect_baseline: 54749.0,
            }
        }

        pub(super) fn boot_a() -> ChannelBaselines {
            boot(53086.0, 54231.0, 53273.0)
        }
        pub(super) fn boot_b() -> ChannelBaselines {
            boot(53587.0, 54024.0, 52904.0)
        }
        /// Derived from the logged transmittance values (R, B); G approximated.
        pub(super) fn boot_c() -> ChannelBaselines {
            boot(48373.0, 49000.0, 49036.0)
        }

        /// Black reference captured on the device (`Black reference captured: R=18, G=18, B=12`).
        pub(super) const BLACK: BlackReference = BlackReference {
            r: 18.0,
            g: 18.0,
            b: 12.0,
        };

        pub(super) type Sample = (
            &'static str,
            fn() -> ChannelBaselines,
            (f32, f32),
            (f32, f32),
            (f32, f32),
        );

        pub(super) fn eval(s: &Sample) -> MeasurementResult {
            let (_, base, r, g, b) = s;
            let baselines = base();
            let sr = SpectralReadings::from_baseline_levels(
                DualReading::new(r.0, r.1),
                DualReading::new(g.0, g.1),
                DualReading::new(b.0, b.1),
                &baselines,
            );
            evaluate_measurement(
                &sr,
                &baselines,
                &BLACK,
                &AlgoAdjustment::default(),
                &RGBMultipliers::default(),
            )
        }

        /// `(name, boot, (r_als, r_white), (g_als, g_white), (b_als, b_white))`
        pub(super) const TIGHT_BLACK: &[Sample] = &[
            ("black ref capture", boot_b, (6.0, 18.0), (26.0, 18.0), (14.0, 12.0)),
            ("black", boot_b, (7.5, 23.0), (26.5, 18.0), (14.5, 15.0)),
            ("black", boot_b, (8.0, 24.0), (28.5, 18.5), (16.5, 15.5)),
            ("black", boot_c, (7.5, 22.0), (27.5, 18.0), (15.5, 14.0)),
        ];

        pub(super) const TIGHT_RED: &[Sample] = &[
            ("red", boot_a, (15.0, 43.0), (22.0, 16.0), (17.0, 12.0)),
            ("red", boot_a, (14.0, 42.0), (20.0, 12.0), (28.0, 26.0)),
            ("red", boot_b, (17.5, 50.5), (32.0, 19.5), (21.5, 20.5)),
            ("red", boot_b, (16.5, 48.0), (30.0, 20.5), (22.0, 21.0)),
            ("red", boot_c, (17.0, 47.5), (27.5, 17.5), (18.5, 16.5)),
            ("red", boot_c, (16.0, 45.0), (27.0, 16.5), (18.0, 15.5)),
        ];

        /// Light leaking past the filament dominates these readings.
        pub(super) const LEAKY: &[Sample] = &[
            ("black leaky", boot_b, (83.5, 219.0), (282.5, 135.0), (818.5, 837.0)),
            ("black leaky", boot_b, (86.0, 220.0), (286.0, 136.0), (820.0, 837.5)),
            ("black leaky", boot_b, (75.5, 198.0), (247.0, 117.5), (727.5, 736.5)),
            ("red leaky", boot_b, (40.0, 109.0), (133.5, 66.5), (363.0, 364.5)),
            ("red leaky", boot_b, (44.5, 113.5), (144.0, 67.5), (422.0, 414.0)),
            ("red leaky", boot_b, (45.0, 113.5), (145.0, 68.0), (454.5, 447.5)),
        ];

        /// `(sample, expected td, expected rgb)`
        pub(super) const TRANSMISSIVE: &[(Sample, f32, (u8, u8, u8))] = &[
            (("lime", boot_b, (101.0, 257.5), (524.5, 272.0), (706.0, 718.0)), 2.3, (213, 215, 1)),
            (("yellow", boot_b, (789.5, 2004.5), (434.5, 265.0), (314.0, 321.0)), 4.3, (255, 232, 0)),
            (("magenta", boot_b, (2054.5, 5204.0), (222.5, 124.0), (929.0, 1208.0)), 7.8, (217, 59, 144)),
        ];

        /// Tightly seated teal (TD 0.6): only 3–4 counts above the black
        /// reference, i.e. inside the spread of repeated black insertions.
        pub(super) const TEAL_AT_NOISE_FLOOR: Sample =
            ("teal", boot_b, (5.0, 18.0), (33.0, 21.0), (18.0, 16.0));
    }

    #[test]
    fn live_tight_black_is_black() {
        for s in live::TIGHT_BLACK {
            let r = live::eval(s);
            assert_eq!(r.rgb, (0, 0, 0), "{}: got #{}", s.0, r.hex_color);
            assert!(r.td <= 0.11, "{}: td {:.2}", s.0, r.td);
            assert!(r.reliable, "{}: should be reliable", s.0);
        }
    }

    #[test]
    fn live_tight_red_is_red() {
        for s in live::TIGHT_RED {
            let r = live::eval(s);
            let dist = calculate_rgb_distance(r.rgb, (214, 2, 18));
            assert!(dist <= 35.0, "{}: got #{} (dist {:.1})", s.0, r.hex_color, dist);
            assert!((r.td - 1.0).abs() <= 0.35, "{}: td {:.2}", s.0, r.td);
            assert!(r.reliable, "{}: should be reliable", s.0);
        }
    }

    #[test]
    fn live_leaky_readings_are_flagged() {
        for s in live::LEAKY {
            let r = live::eval(s);
            assert!(
                !r.reliable,
                "{}: leak {:.0} vs signal {:.0} must be flagged unreliable",
                s.0, r.leak_counts, r.signal_counts
            );
        }
    }

    #[test]
    fn live_transmissive_filaments() {
        for (s, exp_td, exp_rgb) in live::TRANSMISSIVE {
            let r = live::eval(s);
            assert!(r.reliable, "{}: should be reliable", s.0);
            assert!((r.td - exp_td).abs() <= 0.35, "{}: td {:.2} vs {:.2}", s.0, r.td, exp_td);
            let dist = calculate_rgb_distance(r.rgb, *exp_rgb);
            assert!(dist <= 40.0, "{}: got #{} (dist {:.1})", s.0, r.hex_color, dist);
        }
    }

    /// The RED and Teal sessions in logged_data.txt were recorded with a
    /// leaky seating (300+ counts of blue leak vs ~15–30 counts of signal).
    #[test]
    fn logged_red_and_teal_are_leak_dominated() {
        let ds = parse_logged_data(LOGGED_DATA);
        for session in &ds.sessions {
            let readings = session
                .combined_spectral_readings(255, SampleAggregation::SettledMedian)
                .unwrap();
            let res = evaluate_measurement(
                &readings,
                &session.baselines,
                &BlackReference::default(),
                &AlgoAdjustment::default(),
                &RGBMultipliers::default(),
            );
            let leak_dominated = matches!(session.ground_truth.name.as_str(), "RED" | "Teal");
            assert_eq!(res.reliable, !leak_dominated, "{}", session.ground_truth.name);
        }
    }

    #[test]
    fn live_teal_tight_is_below_detection_limit() {
        let r = live::eval(&live::TEAL_AT_NOISE_FLOOR);
        assert_eq!(r.rgb, (0, 0, 0));
    }
}
