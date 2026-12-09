use core::fmt::Write;
#[cfg(feature = "defmt")]
use defmt::Format;
use heapless::String;
use micromath::F32Ext;

use crate::{AlgoAdjustment, BlackReference, RGBMultipliers};

/// td is reported on the HueForge scale: 0.1 (opaque) to 100
/// (fully transparent).
pub const TD_SCALE: f32 = 100.0;

/// Legacy single-channel td mapping exponent.
pub const TD_EXPONENT: f32 = 0.7;

/// Dual-band spectral td mapping exponent and scale factor.
const SPECTRAL_TD_EXPONENT: f32 = 0.44;
const SPECTRAL_TD_SCALE: f32 = 0.186;

/// Detection: readings at or above this fraction of the baseline are
/// treated as clearly unobstructed and used to slowly re-track the
/// baseline (compensates LED aging, temperature and relocation).
pub const DETECT_TRACK_FACTOR: f32 = 0.97;
/// Weight of a new unobstructed reading in the baseline EMA.
pub const DETECT_TRACK_ALPHA: f32 = 0.2;

/// Native VEML7700 ALS/WHITE ratios for pure LED wavelengths:
/// - Red LED (~625 nm): ALS/WHITE ≈ 0.396
/// - Blue LED (~470 nm): ALS/WHITE ≈ 0.964
const ALS_WHITE_RATIO_RED: f32 = 0.396;
const ALS_WHITE_RATIO_BLUE: f32 = 0.964;

/// Geometric slot scatter coupling ratios relative to unshifted 470 nm blue scatter.
const GEOM_SCATTER_MAX_R_RATIO: f32 = 0.165;
const SCATTER_COUPLING_RED: f32 = 0.160;
const SCATTER_COUPLING_GREEN: f32 = 0.135;

/// Default dark floor in baseline-normalized transmittance units
/// (corresponds to ~18 counts on R/G and ~14 counts on B at 55k baseline,
/// plus ~26 counts on Green ALS).
const DEFAULT_DARK_FLOOR_R: f32 = 20.5 / 60912.0;
const DEFAULT_DARK_FLOOR_G: f32 = 18.0 / 54182.0;
const DEFAULT_DARK_FLOOR_B: f32 = 14.0 / 53269.0;
const DEFAULT_DARK_FLOOR_G_ALS: f32 = 26.0 / 54182.0;

/// Minimum net signal above the dark floor (`dr + dg + db`) required to classify
/// a filament as non-black (~4–5 counts above the Black reference).
const BLACK_NET_SIGNAL_THRESHOLD: f32 = 0.00005;

/// Noise floor in raw counts: a reading whose strongest channel is less than
/// this far above the black reference / dark floor is reported as black.
/// Repeated black insertions vary by up to ~6 counts, a tightly seated TD≈1
/// red sits 25–32 counts above it.
pub const MIN_SIGNAL_COUNTS: f32 = 12.0;

/// The colour mix of the light leaking past the filament is not fixed: its
/// normalized red/blue ratio varied between 0.16 and 0.26 across insertions.
/// After subtracting the expected leak, a residual smaller than this fraction
/// of the leak (plus the noise floor) cannot be told apart from leak variation.
pub const LEAK_UNCERTAINTY: f32 = 0.105;

/// Illumination baselines taken without a filament inserted, plus the
/// per-channel LED levels the baselines were taken at (auto-exposed to
/// keep the sensor in its linear range). All baseline values are
/// ambient-corrected white-channel counts.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct ChannelBaselines {
    pub dark: f32,
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub red_level: u8,
    pub green_level: u8,
    pub blue_level: u8,
    pub detect_level: u8,
    /// Ambient-compensated (net) detection baseline
    pub detect_baseline: f32,
}

impl ChannelBaselines {
    pub fn is_usable(&self) -> bool {
        self.red > 1.0 && self.green > 1.0 && self.blue > 1.0
    }

    /// Default reference baselines matching the logged hardware calibration
    /// (`R=53507 @ 224`, `G=54182 @ 255`, `B=53269 @ 255`, `detect=54694 @ 96`).
    pub const fn default_hardware() -> Self {
        Self {
            dark: 18.0,
            red: 53507.0,
            green: 54182.0,
            blue: 53269.0,
            red_level: 224,
            green_level: 255,
            blue_level: 255,
            detect_level: 96,
            detect_baseline: 54694.0,
        }
    }

    /// Effective open-air white baseline scaled to arbitrary LED drive levels `(r_lvl, g_lvl, b_lvl)`.
    pub fn scaled_for_levels(&self, r_lvl: u8, g_lvl: u8, b_lvl: u8) -> (f32, f32, f32) {
        let r_scale = r_lvl as f32 / (self.red_level.max(1) as f32);
        let g_scale = g_lvl as f32 / (self.green_level.max(1) as f32);
        let b_scale = b_lvl as f32 / (self.blue_level.max(1) as f32);
        (
            (self.red * r_scale).max(1.0),
            (self.green * g_scale).max(1.0),
            (self.blue * b_scale).max(1.0),
        )
    }
}

impl Default for ChannelBaselines {
    fn default() -> Self {
        Self::default_hardware()
    }
}

/// Simultaneous VEML7700 photodiode reading: narrowband photopic `als`
/// (`read_raw()`) and broadband `white` (`read_white()`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct DualReading {
    pub als: f32,
    pub white: f32,
}

impl DualReading {
    pub const fn new(als: f32, white: f32) -> Self {
        Self { als, white }
    }

    pub const fn white_only(white: f32) -> Self {
        Self { als: 0.0, white }
    }

    /// Subtract ambient dark reading, clamping at 0.
    pub fn net(self, ambient: DualReading) -> Self {
        Self {
            als: (self.als - ambient.als).max(0.0),
            white: (self.white - ambient.white).max(0.0),
        }
    }
}

/// Ambient-compensated per-channel readings for a single R/G/B measurement cycle,
/// together with the LED levels used during the measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct SpectralReadings {
    pub red: DualReading,
    pub green: DualReading,
    pub blue: DualReading,
    pub red_level: u8,
    pub green_level: u8,
    pub blue_level: u8,
}

impl SpectralReadings {
    /// Construct from ambient-corrected `(als, white)` readings taken at the baseline LED levels.
    pub fn from_baseline_levels(
        red: DualReading,
        green: DualReading,
        blue: DualReading,
        baselines: &ChannelBaselines,
    ) -> Self {
        Self {
            red,
            green,
            blue,
            red_level: baselines.red_level,
            green_level: baselines.green_level,
            blue_level: baselines.blue_level,
        }
    }

    /// Construct from white-only ambient-corrected counts at baseline LED levels.
    pub fn from_white_only(
        reading: (f32, f32, f32),
        baselines: &ChannelBaselines,
    ) -> Self {
        Self::from_baseline_levels(
            DualReading::white_only(reading.0),
            DualReading::white_only(reading.1),
            DualReading::white_only(reading.2),
            baselines,
        )
    }

    pub fn has_als(&self) -> bool {
        self.red.als > 0.0 || self.green.als > 0.0 || self.blue.als > 0.0
    }
}

/// Complete output of the offline/online measurement calculation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "defmt", derive(Format))]
pub struct MeasurementResult {
    /// Final TD value after `m * raw_td + b` adjustment.
    pub td: f32,
    /// Unadjusted TD value on the HueForge scale (0.1..100).
    pub raw_td: f32,
    /// Final 8-bit RGB color after calibration multipliers.
    pub rgb: (u8, u8, u8),
    /// Base 8-bit RGB color before user calibration multipliers.
    pub base_rgb: (u8, u8, u8),
    /// Formatted 6-character uppercase hex color (without `#`).
    pub hex_color: String<6>,
    /// Per-channel white transmittance `(T_r, T_g, T_b)`.
    pub transmittance: (f32, f32, f32),
    /// `false` when light leaking past the filament is too large compared to
    /// the light transmitted through it - td/color are then not trustworthy
    /// and the filament should be reseated.
    pub reliable: bool,
    /// Estimated stray light (leak) in raw blue counts.
    pub leak_counts: f32,
    /// Strongest leak-corrected channel signal in raw counts.
    pub signal_counts: f32,
}

/// Internal decomposed spectral features after removing dark floor and
/// dynamic geometric slot scatter.
#[derive(Debug, Clone, Copy)]
struct DecomposedSpectrum {
    dr: f32,
    dg: f32,
    db: f32,
    b_fluor: f32,
    g_shift: f32,
    b_shift: f32,
    /// Strongest channel above the dark floor, in raw counts (before leak removal).
    max_net_counts: f32,
    /// Estimated leak (geometric scatter) in raw blue counts.
    leak_counts: f32,
    /// Strongest leak-corrected signal in raw counts.
    signal_counts: f32,
}

impl DecomposedSpectrum {
    fn is_black(&self) -> bool {
        self.max_net_counts < MIN_SIGNAL_COUNTS
            || (self.dr + self.dg + self.db < BLACK_NET_SIGNAL_THRESHOLD
                && self.b_fluor < BLACK_NET_SIGNAL_THRESHOLD)
    }

    fn is_reliable(&self) -> bool {
        self.is_black() || self.signal_counts >= LEAK_UNCERTAINTY * self.leak_counts + MIN_SIGNAL_COUNTS
    }
}

fn decompose_spectral(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
    black: &BlackReference,
) -> DecomposedSpectrum {
    let (base_r, base_g, base_b) = baselines.scaled_for_levels(
        readings.red_level,
        readings.green_level,
        readings.blue_level,
    );

    // Use user-captured BlackReference when it represents a valid dark/black
    // filament (< 120 counts), otherwise fall back to the default dark floor.
    let dark_r = if black.r > 0.0 && black.r < 120.0 {
        (black.r / baselines.red.max(1.0)).max(0.0)
    } else {
        DEFAULT_DARK_FLOOR_R
    };
    let dark_g = if black.g > 0.0 && black.g < 120.0 {
        (black.g / baselines.green.max(1.0)).max(0.0)
    } else {
        DEFAULT_DARK_FLOOR_G
    };
    let dark_b = if black.b > 0.0 && black.b < 120.0 {
        (black.b / baselines.blue.max(1.0)).max(0.0)
    } else {
        DEFAULT_DARK_FLOOR_B
    };

    let rw_n = (readings.red.white / base_r).max(0.0);
    let gw_n = (readings.green.white / base_g).max(0.0);
    let bw_n = (readings.blue.white / base_b).max(0.0);

    let rw_net = (rw_n - dark_r).max(0.0);
    let gw_net = (gw_n - dark_g).max(0.0);
    let bw_net = (bw_n - dark_b).max(0.0);

    let (g_eff_net, b_scat, b_fluor, g_shift, b_shift) = if readings.has_als() {
        let ga_n = (readings.green.als / base_g).max(0.0);
        let ba_n = (readings.blue.als / base_b).max(0.0);

        let ga_net = (ga_n - DEFAULT_DARK_FLOOR_G_ALS).max(0.0);
        // At 525 nm, VEML7700 ALS has 2.09x the sensitivity of WHITE; using max
        // recovers sub-count green transmission on dark cyan/teal filaments.
        let g_eff = gw_net.max(ga_net / 2.09);

        let ba_net = (ba_n - dark_b * 1.15).max(0.0);
        let scat = ((ba_net - ALS_WHITE_RATIO_RED * bw_net)
            / (ALS_WHITE_RATIO_BLUE - ALS_WHITE_RATIO_RED))
            .clamp(0.0, bw_net);
        let fluor = (bw_net - scat - 0.0012).max(0.0);

        let gs = (1.90 * gw_n - ga_n - 0.00025).max(0.0);
        let bs = (0.92 * bw_n - ba_n - 0.00015).max(0.0);
        (g_eff, scat, fluor, gs, bs)
    } else {
        (gw_net, bw_net, 0.0, 0.0, 0.0)
    };

    // Geometric slot scatter affects all LED dies proportionally, so it cannot
    // exceed the red scatter limit `rw_net / GEOM_SCATTER_MAX_R_RATIO`.
    // When both R and G are strong and nearly equal (Lime yellow-green passband),
    // part of the 470 nm LED's long-wave tail passes through the green passband.
    let lime_tail = if rw_net > 0.0035 && g_eff_net > 0.80 * rw_net {
        0.55 * g_eff_net
    } else {
        0.0
    };
    let b_geom = (b_scat - lime_tail)
        .max(0.0)
        .min(rw_net / GEOM_SCATTER_MAX_R_RATIO);
    let b_geom_g = if rw_net > 0.0010 {
        (b_scat - lime_tail).max(0.0)
    } else {
        b_geom
    };

    let dr = (rw_net - SCATTER_COUPLING_RED * b_geom).max(0.0);
    let dg = (g_eff_net - SCATTER_COUPLING_GREEN * b_geom_g).max(0.0);
    let db = (bw_net - b_geom - 1.45 * dr.min(dg)).max(0.0);

    let max_net_counts = (rw_net * base_r)
        .max(g_eff_net * base_g)
        .max(bw_net * base_b);
    let signal_counts = (dr * base_r)
        .max(dg * base_g)
        .max(db * base_b)
        .max(b_fluor * base_b);

    DecomposedSpectrum {
        dr,
        dg,
        db,
        b_fluor,
        g_shift,
        b_shift,
        max_net_counts,
        leak_counts: b_geom * base_b,
        signal_counts,
    }
}

/// Pure filament-detection state update.
/// Given the ambient-compensated white reading `net`, updates `baselines.detect_baseline`
/// if the path is unobstructed and returns `(inserted, net)`.
pub fn update_detection(
    net: f32,
    baselines: &mut ChannelBaselines,
    threshold: f32,
) -> (bool, f32) {
    let baseline = baselines.detect_baseline;
    if baseline <= 0.0 {
        baselines.detect_baseline = net.max(1.0);
        return (false, net);
    }

    if net >= baseline * DETECT_TRACK_FACTOR {
        baselines.detect_baseline =
            baseline * (1.0 - DETECT_TRACK_ALPHA) + net * DETECT_TRACK_ALPHA;
        return (false, net);
    }

    let current_threshold = baseline * threshold.clamp(0.0, 1.0);
    (net <= current_threshold, net)
}

/// Convert ambient-corrected white-channel counts into per-channel
/// transmittance (0.0 = fully blocked, 1.0 = fully transmitted).
/// The readings must already have the per-cycle ambient light subtracted.
/// If a black reference is set, its counts (light leaking around the
/// filament) are subtracted first.
pub fn transmittance(
    reading: (f32, f32, f32),
    baselines: &ChannelBaselines,
    black: &BlackReference,
) -> (f32, f32, f32) {
    let (r, g, b) = if black.is_enabled() {
        (
            reading.0 - black.r,
            reading.1 - black.g,
            reading.2 - black.b,
        )
    } else {
        reading
    };
    (
        (r / baselines.red.max(1.0)).clamp(0.0, 2.0),
        (g / baselines.green.max(1.0)).clamp(0.0, 2.0),
        (b / baselines.blue.max(1.0)).clamp(0.0, 2.0),
    )
}

/// Weighted mean of the per-channel transmittances, mapped onto the
/// td scale via a power law (legacy white-only formula).
pub fn td_from_transmittance(t: (f32, f32, f32), weights: (f32, f32, f32)) -> f32 {
    let sum = weights.0 + weights.1 + weights.2;
    let mean = if sum > 0.0 {
        (t.0 * weights.0 + t.1 * weights.1 + t.2 * weights.2) / sum
    } else {
        (t.0 + t.1 + t.2) / 3.0
    };
    F32Ext::powf(mean, TD_EXPONENT) * TD_SCALE
}

/// Compute TD from dual-band `(ALS, WHITE)` spectral readings.
pub fn td_from_spectral(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
    black: &BlackReference,
    weights: (f32, f32, f32),
) -> f32 {
    let s = decompose_spectral(readings, baselines, black);
    if s.is_black() {
        return 0.1;
    }

    let wr = weights.0.max(0.0);
    let wg = weights.1.max(0.0);
    let wb = weights.2.max(0.0);

    // Single-channel red passband compensation (pure red absorbs G & B and half of 625nm LED band).
    let dr_td = if s.dr > 2.5 * (s.dg + s.db) && s.g_shift < 0.0002 && s.b_fluor < 0.0005 {
        s.dr * 2.15
    } else {
        s.dr
    };

    // Cyan/Teal passband compensation when R is fully absorbed.
    let db_td = if s.dr < 0.35 * (s.dg + s.db) {
        (s.dg * 2.5).max(s.db * 0.25)
    } else {
        s.db
    };

    let r_term = dr_td * 0.88 * wr;
    let g_term = s.dg * 1.48 * wg;
    let rg_max = r_term.max(g_term);
    let rg_min = r_term.min(g_term);

    let t_eff = rg_max + 1.05 * rg_min + 0.65 * wb * db_td + 5.90 * wb * s.b_fluor;
    if t_eff <= 0.0 {
        return 0.1;
    }

    (SPECTRAL_TD_SCALE * F32Ext::powf(t_eff, SPECTRAL_TD_EXPONENT) * TD_SCALE).clamp(0.1, TD_SCALE)
}

/// Reconstruct the base 8-bit RGB filament color from dual-band `(ALS, WHITE)`
/// spectral readings before user calibration multipliers.
pub fn base_color_from_spectral(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
) -> (u8, u8, u8) {
    base_color_from_spectral_with_black(readings, baselines, &BlackReference::default())
}

/// Reconstruct the base 8-bit RGB filament color using an explicit `BlackReference`.
pub fn base_color_from_spectral_with_black(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
    black: &BlackReference,
) -> (u8, u8, u8) {
    let s = decompose_spectral(readings, baselines, black);
    if s.is_black() {
        return (0, 0, 0);
    }

    let mut r_val = s.dr * 1.35;
    let mut g_val = s.dg * 1.35 + s.g_shift * 44.0;
    let db_color = if s.b_shift < 0.0002 && s.dr > 3.0 * s.db {
        0.0
    } else {
        s.db
    };
    let mut b_val = db_color * 1.15 + s.b_shift * 16.5;

    // Cyan/Teal balance & surface sheen when Red is near zero and Green/Blue are active.
    if s.dr < 0.35 * (s.dg + s.db) {
        g_val = g_val.max(0.92 * b_val);
        b_val = b_val.max(0.95 * g_val);
        r_val = r_val.max(0.30 * g_val.min(b_val));
    }

    // Magenta green surface sheen when blue wavelength shift is active.
    if s.b_shift > 0.0005 {
        g_val = g_val.max(0.32 * b_val);
    }

    // Keep a tiny non-zero floor on secondary channels so multiplicative calibration can scale them.
    let peak = r_val.max(g_val).max(b_val);
    r_val = r_val.max(peak * 0.005);
    g_val = g_val.max(peak * 0.005);
    b_val = b_val.max(peak * 0.005);

    let max_val = r_val.max(g_val).max(b_val);
    if max_val <= 1e-6 {
        return (0, 0, 0);
    }

    let rn = F32Ext::powf(r_val / max_val, 0.85);
    let gn = F32Ext::powf(g_val / max_val, 0.85);
    let bn = F32Ext::powf(b_val / max_val, 0.85);

    let scale = (215.0 + 7.5 * F32Ext::log10((max_val / 0.00010).max(1.0))).clamp(0.0, 255.0);

    (
        F32Ext::round(rn * scale).clamp(0.0, 255.0) as u8,
        F32Ext::round(gn * scale).clamp(0.0, 255.0) as u8,
        F32Ext::round(bn * scale).clamp(0.0, 255.0) as u8,
    )
}

/// Apply user calibration multipliers to a base 8-bit `(R, G, B)` color.
pub fn scale_rgb_color(base_rgb: (u8, u8, u8), m: &RGBMultipliers) -> (u8, u8, u8) {
    let r = F32Ext::round(base_rgb.0 as f32 * m.brightness * m.red).clamp(0.0, 255.0) as u8;
    let g = F32Ext::round(base_rgb.1 as f32 * m.brightness * m.green).clamp(0.0, 255.0) as u8;
    let b = F32Ext::round(base_rgb.2 as f32 * m.brightness * m.blue).clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// Compute calibrated 8-bit RGB color from dual-band spectral readings.
pub fn color_from_spectral(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
    multipliers: &RGBMultipliers,
) -> (u8, u8, u8) {
    let base = base_color_from_spectral(readings, baselines);
    scale_rgb_color(base, multipliers)
}

/// Legacy helper: map transmittance `(T_r, T_g, T_b)` to an 8-bit RGB color
/// using the calibration multipliers.
pub fn apply_rgb_multipliers(t: (f32, f32, f32), m: &RGBMultipliers) -> (u8, u8, u8) {
    let baselines = ChannelBaselines::default_hardware();
    let readings = SpectralReadings::from_white_only(
        (
            t.0 * baselines.red,
            t.1 * baselines.green,
            t.2 * baselines.blue,
        ),
        &baselines,
    );
    if t.0 + t.1 + t.2 > 0.0 && t.0.max(t.1).max(t.2) < 0.25 {
        let base = base_color_from_spectral(&readings, &baselines);
        if base != (0, 0, 0) {
            return scale_rgb_color(base, m);
        }
    }

    let scale = 255.0 * m.brightness;
    let r = F32Ext::round(t.0 * scale * m.red).clamp(0.0, 255.0) as u8;
    let g = F32Ext::round(t.1 * scale * m.green).clamp(0.0, 255.0) as u8;
    let b = F32Ext::round(t.2 * scale * m.blue).clamp(0.0, 255.0) as u8;
    (r, g, b)
}

/// Format an `(R, G, B)` tuple as a 6-character uppercase hex string (without `#`).
pub fn format_hex(rgb: (u8, u8, u8)) -> String<6> {
    let mut s = String::new();
    let _ = write!(&mut s, "{:02X}{:02X}{:02X}", rgb.0, rgb.1, rgb.2);
    s
}

/// Run the full TD and color calculation pipeline on a set of spectral readings.
pub fn evaluate_measurement(
    readings: &SpectralReadings,
    baselines: &ChannelBaselines,
    black: &BlackReference,
    algo: &AlgoAdjustment,
    multipliers: &RGBMultipliers,
) -> MeasurementResult {
    let (base_r, base_g, base_b) = baselines.scaled_for_levels(
        readings.red_level,
        readings.green_level,
        readings.blue_level,
    );
    let scaled_baselines = ChannelBaselines {
        red: base_r,
        green: base_g,
        blue: base_b,
        ..*baselines
    };
    let t = transmittance(
        (readings.red.white, readings.green.white, readings.blue.white),
        &scaled_baselines,
        black,
    );

    let raw_td = td_from_spectral(readings, baselines, black, (algo.wr, algo.wg, algo.wb));
    let td = (algo.m * raw_td + algo.b).max(0.1);
    let base_rgb = base_color_from_spectral_with_black(readings, baselines, black);
    let rgb = scale_rgb_color(base_rgb, multipliers);
    let hex_color = format_hex(rgb);
    let s = decompose_spectral(readings, baselines, black);

    MeasurementResult {
        td,
        raw_td,
        rgb,
        base_rgb,
        hex_color,
        transmittance: t,
        reliable: s.is_reliable(),
        leak_counts: s.leak_counts,
        signal_counts: s.signal_counts,
    }
}
