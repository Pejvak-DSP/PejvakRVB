//! # PEJVAK RVB – CloudReverb Rust Port (GPL-3.0)
//!
//! Faithful Rust port of Valdemar Erlingsson's CloudReverb (legacy-v1).
//! The DSP is a direct translation of `audio_engine/*.h`. The plugin
//! wrapper mirrors the C++ `PluginProcessor`'s 49-parameter model,
//! including the DiffusionFeedback 0.92 DSP clamp and the tail-aware
//! Smart Idle logic.
//!
//! On top of the 49 CloudSeed parameters, this wrapper exposes the
//! PEJVAK Texture Rack (six post-reverb layers) and the Velvet-Noise
//! diffusion stage. All extension parameters default to 0 / neutral,
//! so a freshly loaded instance is bit-identical to plain CloudReverb.
//!
//! ## Audio-thread guarantees
//!
//! * Zero heap allocation inside `process()`. All buffers are sized in
//!   `activate()` and reused in place.
//! * Every parameter is cached. Only parameters whose value actually
//!   changed are forwarded to the DSP core, so the expensive
//!   recomputation inside `ReverbChannel` (SHA-256 seed series,
//!   delay-line layouts, filter updates) runs only on user input.
//! * The entire DSP chain is wrapped in `catch_unwind`, so a panic in
//!   any layer is contained and cannot crash the host.

#![allow(non_snake_case)]

use fdn_reverb_core::cloudseed::{
    scaled_parameter_value, Parameter, ReverbController, ReverbEngine, TextureParamId,
    DEFAULT_PARAMS, PARAM_COUNT,
};
use nice_plug::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(feature = "gui-egui")]
pub mod editor;

#[cfg(feature = "gui-egui")]
pub mod presets;

#[cfg(feature = "gui-egui")]
mod manual;

#[cfg(feature = "gui-egui")]
pub mod updater;

#[cfg(feature = "diag-log")]
pub mod diag;

// ============================================================================
// Constants
// ============================================================================

/// Threshold below which a signal is considered "silent" for the
/// purposes of the Smart Idle logic. When both the input and the
/// output peaks stay below this level for `IDLE_HOLD_S` seconds,
/// the plugin enters sleep mode and skips DSP entirely.
///
/// -100 dBFS is well below the noise floor of any real converter
/// and far below the lowest level a user can perceive in a mix. It
/// is chosen so that even a very quiet reverb tail has finished
/// decaying before sleep kicks in.
const SLEEP_LEVEL: f32 = 1.0e-5;

/// Threshold above which a sleeping plugin wakes up.
///
/// Deliberately 10× `SLEEP_LEVEL`, creating a hysteresis band that
/// prevents the plugin from flapping between awake and asleep on
/// borderline signals. A single threshold would cause a continuous
/// on-off oscillation on any signal whose peak hovers around the
/// value, which is both wasteful (CPU) and potentially audible
/// (intermittent gaps in the output).
const WAKE_LEVEL: f32 = 1.0e-4;

/// How long both input and output must stay below `SLEEP_LEVEL`
/// before the plugin goes to sleep, in seconds.
const IDLE_HOLD_S: f32 = 0.5;

/// C++ `PluginProcessor.cpp` clamps DiffusionFeedback's DSP value to 0.92.
const DIFFUSION_FEEDBACK_CAP: f64 = 0.92;

/// Total number of Texture-Rack + Velvet-Noise parameters. Kept as a
/// named constant so the cache-array type stays readable; its value
/// comes from the enum itself so the two cannot drift apart silently.
const TEX_COUNT: usize = TextureParamId::COUNT;

/// Compile-time sanity check: the plugin cache array is sized for
/// exactly 32 texture parameters. If a new variant is added to
/// `TextureParamId`, this assertion fails the build and forces a
/// deliberate review of `TEX_COUNT` and the push order in
/// `process_inner()`.
const _: () = assert!(
    TextureParamId::COUNT == 32,
    "TextureParamId::COUNT changed — review TEX_COUNT and push_tex ordering",
);

/// Default texture-chain order, packed one byte per slot:
/// `[0, 1, 2, 3, 4, 5]` = Shimmer → Mist → Drift → Crystal → Scatter → Bloom.
const DEFAULT_TEXTURE_ORDER_PACKED: u64 = 0x0000_0504_0302_0100;

// ============================================================================
// Smart Idle (matches C++ `AudioPluginAudioProcessor::processBlock`)
// ============================================================================

/// Two-level silence detector that lets the plugin skip DSP work
/// during long stretches of silence.
///
/// State transitions:
///
/// ```text
///                          in_peak ≥ WAKE_LEVEL
///                    ┌─────────────────────────────────┐
///                    ▼                                 │
///                  AWAKE                             ASLEEP
///                    │                                 ▲
///                    └── (in_peak < SLEEP_LEVEL ───────┘
///                        and out_peak < SLEEP_LEVEL
///                        for IDLE_HOLD_S seconds)
/// ```
///
/// The two-threshold design (`WAKE_LEVEL` > `SLEEP_LEVEL`) is
/// essential: with a single threshold, any signal whose peak hovers
/// around that value would cause the plugin to oscillate between
/// the two states every block, which is both wasteful (CPU) and
/// potentially audible (intermittent gaps in the output).
struct TailIdle {
    /// True while the plugin is in sleep mode.
    sleeping: bool,
    /// Accumulated count of consecutive silent samples (not blocks).
    silent_samples: usize,
    /// Set to `true` for exactly one block after a sleep → awake
    /// transition. The caller uses this to invalidate its parameter
    /// caches exactly once per wake-up. Cleared at the start of every
    /// `wake_check` call, and only set back to `true` if we actually
    /// wake up this block.
    did_wake: bool,
}

impl TailIdle {
    fn new() -> Self {
        Self {
            sleeping: false,
            silent_samples: 0,
            did_wake: false,
        }
    }

    /// Returns true if the plugin should process audio this block.
    ///
    /// Sets `did_wake()` to `true` for the one block in which the
    /// plugin transitions from ASLEEP to AWAKE.
    #[inline]
    fn wake_check(&mut self, in_peak: f32) -> bool {
        // Reset the one-shot wake flag at the top of every call. It
        // is set back to `true` only if we actually wake up this
        // block.
        self.did_wake = false;

        if self.sleeping {
            if in_peak >= WAKE_LEVEL {
                self.sleeping = false;
                self.silent_samples = 0;
                self.did_wake = true;
                return true;
            }
            return false;
        }
        true
    }

    /// True for exactly one block after a sleep → awake transition.
    ///
    /// The caller (`process_inner`) uses this to invalidate its
    /// parameter caches so that every parameter is re-pushed to the
    /// DSP engine on the first block after waking up. Without this,
    /// a parameter change that the host makes while the plugin is
    /// asleep would be silently swallowed by the cache: the audio
    /// thread never saw it, so `last_pushed` still holds the old
    /// value and the next block skips the push.
    #[inline]
    fn did_wake(&self) -> bool {
        self.did_wake
    }

    /// Accumulates silent samples and returns `true` the first time
    /// the hold threshold is reached (i.e. the plugin should go to
    /// sleep).
    ///
    /// Returns `false` on every subsequent silent block while
    /// sleeping, so the caller only runs its sleep-time cleanup
    /// exactly once per transition, not on every silent block.
    #[inline]
    fn sleep_check(
        &mut self,
        in_peak: f32,
        out_peak: f32,
        samples: usize,
        hold_samples: usize,
    ) -> bool {
        if self.sleeping {
            return false;
        }

        if in_peak < SLEEP_LEVEL && out_peak < SLEEP_LEVEL {
            self.silent_samples = self.silent_samples.saturating_add(samples);
            if self.silent_samples >= hold_samples {
                self.sleeping = true;
                self.silent_samples = 0;
                return true;
            }
        } else {
            self.silent_samples = 0;
        }
        false
    }
}

// ============================================================================
// Parameter helpers
// ============================================================================

#[inline]
fn bool_to_f64(b: bool) -> f64 {
    if b {
        1.0
    } else {
        0.0
    }
}

/// Creates a 0..1 normalised `FloatParam` for the given CloudSeed
/// parameter index, wired to the physical-value display and parse
/// functions.
///
/// Parameters whose physical value is inherently discrete (tap counts,
/// line counts, diffusion-stage counts) get an explicit
/// `with_step_size` so that:
///
///   * the host's automation lanes snap to the correct integer
///     positions, instead of moving smoothly through values that
///     truncate to the same integer,
///   * the host's "next value" / "previous value" navigation for
///     automation points works sensibly,
///   * the DAW's generic slider (if it shows one) has the right
///     number of stops.
fn p_norm(index: usize) -> FloatParam {
    let default = DEFAULT_PARAMS[index] as f32;
    let step_size: Option<f32> = match index {
        5 => Some(1.0 / 49.0),
        10 => Some(1.0 / 7.0),
        14 => Some(1.0 / 11.0),
        18 => Some(1.0 / 7.0),
        _ => None,
    };

    let display_name: &str = match index {
        40 => "Late", // CloudSeed "MainOut" is labelled "Late" in the UI.
        _ => Parameter::from_index(index).unwrap().name(),
    };

    let param = FloatParam::new(
        display_name,
        default,
        FloatRange::Linear { min: 0.0, max: 1.0 },
    )
    .with_value_to_string(Arc::new(move |v| display_parameter(index, v)))
    .with_string_to_value(Arc::new(move |s| parse_parameter(index, s)));

    match step_size {
        Some(s) => param.with_step_size(s),
        None => param,
    }
}

/// Formats a normalised parameter value as its physical-unit string
/// (e.g. "250 ms", "-12.3 dB", "post").
fn display_parameter(index: usize, normalized: f32) -> String {
    use Parameter::*;
    let p = match Parameter::from_index(index) {
        Some(p) => p,
        None => return format!("{:.2}", normalized),
    };
    let v = scaled_parameter_value(index, normalized as f64);
    match p {
        InputMix => format!("{:.2}", v),
        PreDelay => format!("{:.0} ms", v),
        HighPass
        | LowPass
        | PostLowShelfFrequency
        | PostHighShelfFrequency
        | PostCutoffFrequency => format!("{:.0} Hz", v),
        TapCount => format!("{:.0} taps", v),
        TapLength => format!("{:.0} ms", v),
        TapGain => format!("{:.1} dB", 20.0 * v.max(1e-9).log10()),
        TapDecay => format!("{:.2}", v),
        DiffusionStages | LateDiffusionStages => format!("{:.0} stages", v),
        DiffusionDelay | LateDiffusionDelay => format!("{:.0} ms", v),
        DiffusionFeedback | LateDiffusionFeedback => format!("{:.2}", v),
        LineCount => format!("{:.0} lines", v),
        LineDelay => format!("{:.0} ms", v),
        LineDecay => {
            if v < 1.0 {
                format!("{:.0} ms", v * 1000.0)
            } else {
                format!("{:.2} s", v)
            }
        }
        PostLowShelfGain | PostHighShelfGain => format!("{:.1} dB", 20.0 * v.max(1e-9).log10()),
        EarlyDiffusionModAmount | LineModAmount | LateDiffusionModAmount => {
            format!("{:.2} ms", v)
        }
        EarlyDiffusionModRate | LineModRate | LateDiffusionModRate => format!("{:.2} Hz", v),
        TapSeed | DiffusionSeed | DelaySeed | PostDiffusionSeed => format!("{:.0}", v),
        CrossSeed => format!("{:.2}", v),
        DryOut | PredelayOut | EarlyOut | MainOut => {
            let db = 20.0 * v.max(1e-9).log10();
            if db <= -59.5 {
                "-inf".to_string()
            } else {
                format!("{:.1} dB", db)
            }
        }
        WidthOut => format!("{:.0} %", v * 100.0),
        LateStageTap => {
            if normalized < 0.5 {
                "pre".to_string()
            } else {
                "post".to_string()
            }
        }
        HiPassEnabled | LowPassEnabled | LowShelfEnabled | HighShelfEnabled | CutoffEnabled
        | Interpolation => {
            if normalized < 0.5 {
                "off".to_string()
            } else {
                "on".to_string()
            }
        }
        TapEnabled | DiffusionEnabled | LateDelayEnabled | LateDiffusionEnabled => {
            if normalized < 0.5 {
                "off".to_string()
            } else {
                "on".to_string()
            }
        }
    }
}

/// Parses a physical-unit string back into a normalised parameter
/// value by bisecting the forward `scaled_parameter_value` map.
fn parse_parameter(index: usize, s: &str) -> Option<f32> {
    let t = s.trim().to_lowercase();
    if t.starts_with("-inf") {
        return Some(0.0);
    }
    if t == "on" {
        return Some(1.0);
    }
    if t == "off" {
        return Some(0.0);
    }
    if t == "pre" {
        return Some(0.0);
    }
    if t == "post" {
        return Some(1.0);
    }
    let cleaned: String = t
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
        .collect();
    let val: f64 = cleaned.parse().ok()?;

    // Parameter families that need unit-aware heuristics when the user
    // types a bare number without the suffix.
    //
    //   * dB params  (7, 21, 23, 37, 38, 39, 40):  bare "-6" → -6 dB,
    //     because the physical range is 0..1 and no bare number > 1 or
    //     ≤ 0 can be a raw value. Bare "0.5" still means raw 0.5.
    //   * % param    (41):                          bare "50" → 50 %,
    //     because the physical range is 0..2 and bare "50" cannot be a
    //     raw 0..1 value. Bare "0.5" is still raw 0.5 (50 %).
    //   * LineDecay  (16):                          bare "500" → 500 ms,
    //     because the display already shows ms below 1 s. Bare "3"
    //     stays 3 s.
    let is_db = matches!(index, 7 | 21 | 23 | 37 | 38 | 39 | 40);
    let is_pct = index == 41;
    let line_decay = Parameter::LineDecay as usize;

    let target: f64 = if t.contains("db") || (is_db && (val <= 0.0 || val > 1.0)) {
        10f64.powf(val / 20.0)
    } else if t.contains('%') || (is_pct && val > 1.0) {
        val / 100.0
    } else if index == line_decay {
        if t.contains("ms") {
            val / 1000.0
        } else if t.contains('s') {
            val
        } else {
            // Bare numbers: >= 60 are milliseconds, < 60 are seconds
            if val >= 60.0 {
                val / 1000.0
            } else {
                val
            }
        }
    } else {
        val
    };

    let mut lo = 0.0f64;
    let mut hi = 1.0f64;
    let increasing = scaled_parameter_value(index, 1.0) >= scaled_parameter_value(index, 0.0);
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        let v = scaled_parameter_value(index, mid);
        if (v < target) == increasing {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    // ---- f32 truncation-boundary fix ----------------------------
    //
    // After bisection we have a very narrow f64 interval around the
    // true crossing point, but the parameter is stored as f32. When
    // we cast the midpoint to f32, the rounding can push it just
    // *below* the crossing — which is fatal for parameters whose
    // `scaled_parameter_value` uses `(p * A) as i64` truncation
    // (PreDelay, TapLength, DiffusionDelay, LineDelay,
    // LateDiffusionDelay). There, `scaled(f32)` returns
    // `target - 1` because truncation drops the fractional part.

    let p_center = (0.5 * (lo + hi)) as f32;
    let v_center = scaled_parameter_value(index, p_center as f64);
    if v_center == target {
        return Some(p_center);
    }

    // Try the direction that should move us toward the target
    // first, then the opposite direction if that overshoots.
    let need_up = (v_center < target) == increasing;
    let first_sign: i64 = if need_up { 1 } else { -1 };

    let mut best = p_center;
    let mut best_dist = (v_center - target).abs();

    for sign in [first_sign, -first_sign] {
        let mut bits = p_center.to_bits() as i64;
        for _ in 0..64 {
            bits += sign;
            if bits < 0 || bits > 1.0f32.to_bits() as i64 {
                break;
            }
            let p = f32::from_bits(bits as u32);
            if !(0.0..=1.0).contains(&p) {
                break;
            }
            let v = scaled_parameter_value(index, p as f64);
            if v == target {
                return Some(p);
            }
            let d = (v - target).abs();
            if d < best_dist {
                best = p;
                best_dist = d;
            }
        }
    }

    Some(best)
}

/// Push one Texture-Rack parameter into the DSP core **only if its
/// value differs from the cached value**. Uses the typed enum so the
/// controller can dispatch with a jump table instead of a string match.
#[inline]
fn push_tex(
    ctrl: &mut ReverbController,
    cache: &mut [f64; TEX_COUNT],
    id: TextureParamId,
    value: f64,
) {
    let idx = id.index();
    if value != cache[idx] {
        ctrl.set_texture_parameter(id, value);
        cache[idx] = value;
    }
}

/// Return type of every `with_string_to_value` closure.
///
/// Factored into an alias so the fully-spelled-out type does not
/// trip `clippy::type_complexity` in the 20 parser functions below.
type Parser = Arc<dyn Fn(&str) -> Option<f32> + Send + Sync>;

// ============================================================================
// Unit-aware string → value parsers
// ============================================================================
//
// Every parameter whose text display carries a unit suffix ("%", "ms", "s",
// "Hz", "dB", "st", "smp", "p/s", "g/s", "x") needs a matching
// `with_string_to_value` closure so that typing the displayed value back
// returns the exact same parameter value. `nice-plug`'s default parser only
// understands bare numbers in the normalised 0..1 range, which silently
// clamps anything else (typing "50" into a % parameter gives 100 %, not
// 50 %). Every extension parameter below is wired through these helpers.
//
// Design notes:
//   * Every parser clamps to [0, 1], matching what a slider would do.
//   * Every parser returns `None` for unparseable input, which tells
//     nice-plug to reject the edit and keep the previous value.
//   * Bare numbers are given a family-specific heuristic (`%`, `dB`, `ms`)
//     so the user can type "50" or "-6" without the suffix and still get
//     the intuitive result.

/// Splits `"500 ms"` → `(500.0, "ms")`, `"-6.0 dB"` → `(-6.0, "db")`,
/// `"50 %"` → `(50.0, "%")`, `"-6"` → `(-6.0, "")`.
fn parse_num_unit(s: &str) -> Option<(f64, String)> {
    let t = s.trim().to_lowercase();
    if t.is_empty() {
        return None;
    }
    let num_start = t.find(|c: char| c.is_ascii_digit() || c == '-' || c == '+' || c == '.')?;
    let num_end = t
        .rfind(|c: char| c.is_ascii_digit() || c == '.')
        .map(|p| p + 1)?;
    if num_end <= num_start {
        return None;
    }
    let value: f64 = t[num_start..num_end].parse().ok()?;
    Some((value, t[num_end..].trim().to_string()))
}

/// Inverse of a linear display formula `display = offset + scale * v`.
fn linear_parser(offset: f64, scale: f64) -> Parser {
    Arc::new(move |s| {
        let (n, _) = parse_num_unit(s)?;
        Some(((n - offset) / scale).clamp(0.0, 1.0) as f32)
    })
}

/// `%` display (`v * 100`). Bare numbers > 1 are treated as percent,
/// so `"50"` → 0.50 but `"0.5"` → 0.50 (both work).
fn percent_parser() -> Parser {
    Arc::new(|s| {
        let (n, unit) = parse_num_unit(s)?;
        let v = if unit.contains('%') || n > 1.0 {
            n / 100.0
        } else {
            n
        };
        Some(v.clamp(0.0, 1.0) as f32)
    })
}

/// Escape hatch: receives the parsed number and the lowercased suffix.
fn custom_parser<F>(f: F) -> Parser
where
    F: Fn(f64, &str) -> Option<f32> + Send + Sync + 'static,
{
    Arc::new(move |s| {
        let (n, unit) = parse_num_unit(s)?;
        f(n, &unit)
    })
}

// ---- FFDN-specific parsers -------------------------------------------

/// `FfdnDecay` display is "500 ms" below 1 s and "2.50 s" above.
/// Accept both, plus bare numbers as seconds.
fn ffdn_decay_parser() -> Parser {
    Arc::new(|s| {
        let (n, unit) = parse_num_unit(s)?;
        let secs = if unit == "ms" { n / 1000.0 } else { n };
        Some(((secs - 0.1) / 59.9).clamp(0.0, 1.0) as f32)
    })
}

/// `FfdnMatrix` display is "House" / "Velvet".
fn matrix_parser() -> Parser {
    Arc::new(|s| match s.trim().to_lowercase().as_str() {
        "house" | "householder" => Some(0.0),
        "velvet" => Some(1.0),
        _ => None,
    })
}

/// `FfdnTiltAmt` display is `(v - 0.5) * 12` dB.
fn tilt_amount_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        Some((n / 12.0 + 0.5).clamp(0.0, 1.0) as f32)
    })
}

/// `FfdnLines` display is `4 + round(v * 12)`, integer 4..16.
/// The result is snapped to the 1/12 grid so `with_step_size` stays
/// consistent across `set_parameter` and `set_parameter_normalized`.
fn ffdn_lines_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        let k = (n - 4.0).round().clamp(0.0, 12.0);
        Some((k / 12.0) as f32)
    })
}

/// `FfdnLoopHP` display is "off" at 20 Hz, then `20 * 25^v` Hz.
/// "off" maps to **0.0** (physical bypass = 20 Hz, the minimum).
fn loop_hp_parser() -> Parser {
    let f = custom_parser(|n, _| Some(((n / 20.0).ln() / 25.0_f64.ln()).clamp(0.0, 1.0) as f32));
    Arc::new(move |s| {
        if s.trim().eq_ignore_ascii_case("off") {
            Some(0.0)
        } else {
            f(s)
        }
    })
}

/// `FfdnLoopLP` display is "off" at 20 kHz, then `2000 * 10^v` Hz.
/// "off" maps to **1.0** (physical bypass = 20 kHz, the maximum).
fn loop_lp_parser() -> Parser {
    let f = custom_parser(|n, _| Some(((n / 2000.0).ln() / 10.0_f64.ln()).clamp(0.0, 1.0) as f32));
    Arc::new(move |s| {
        if s.trim().eq_ignore_ascii_case("off") {
            Some(1.0)
        } else {
            f(s)
        }
    })
}

// ---- Texture-specific parsers ----------------------------------------

/// `ShimmerPitch` display is `round((v - 0.5) * 24)` semitones.
/// The parser re-quantises to the nearest semitone.
fn shimmer_pitch_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        let semis = n.round();
        Some((semis / 24.0 + 0.5).clamp(0.0, 1.0) as f32)
    })
}

/// `CrystalDensity` display is `20 + (1 - v) * 230` ms (reverse-linear).
fn crystal_density_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        Some((1.0 - (n - 20.0) / 230.0).clamp(0.0, 1.0) as f32)
    })
}

/// `ScatterDensity` display is `1000 / (15 + (1 - v) * 385)` grains/s.
/// Accepts "g/s", "grains/s", "/s", "ms", or a bare number
/// (< 100 assumed to be grains/s, otherwise milliseconds).
fn scatter_density_parser() -> Parser {
    Arc::new(|s| {
        let (n, unit) = parse_num_unit(s)?;
        let interval_ms = if unit.contains("ms") {
            n
        } else if unit.contains("grain") || unit.contains("/s") || n < 100.0 {
            1000.0 / n.max(0.001)
        } else {
            n
        };
        Some((1.0 - (interval_ms - 15.0) / 385.0).clamp(0.0, 1.0) as f32)
    })
}

/// `ScatterSpeed` display is `80 + (1 - v) * 1420` ms (reverse-linear).
fn scatter_speed_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        Some((1.0 - (n - 80.0) / 1420.0).clamp(0.0, 1.0) as f32)
    })
}

/// `BloomRise` display is `50 + (1 - v) * 1950` ms, shown as s above 1 s.
fn bloom_rise_parser() -> Parser {
    Arc::new(|s| {
        let (n, unit) = parse_num_unit(s)?;
        let ms = if unit == "s" || unit == "sec" {
            n * 1000.0
        } else {
            n
        };
        Some((1.0 - (ms - 50.0) / 1950.0).clamp(0.0, 1.0) as f32)
    })
}

// ---- ILLUSION-specific parsers ---------------------------------------

/// `IllusionStill` display is "scattered" / "calm" / `v * 100` %.
fn still_parser() -> Parser {
    Arc::new(|s| {
        let t = s.trim().to_lowercase();
        match t.as_str() {
            "scattered" => Some(0.0),
            "calm" => Some(1.0),
            _ => {
                let (n, unit) = parse_num_unit(s)?;
                let v = if unit.contains('%') || n > 1.0 {
                    n / 100.0
                } else {
                    n
                };
                Some(v.clamp(0.0, 1.0) as f32)
            }
        }
    })
}

/// `IllusionAura` display is "unison" at 0 st, else `round((v - 0.5) * 48)` st.
fn aura_parser() -> Parser {
    Arc::new(|s| {
        let t = s.trim().to_lowercase();
        if t == "unison" {
            return Some(0.5);
        }
        let (n, _) = parse_num_unit(s)?;
        Some((n / 48.0 + 0.5).clamp(0.0, 1.0) as f32)
    })
}

/// `IllusionWide` display is "mono" at 0, else `v * 200` %.
fn wide_parser() -> Parser {
    Arc::new(|s| {
        let t = s.trim().to_lowercase();
        if t == "mono" {
            return Some(0.0);
        }
        let (n, unit) = parse_num_unit(s)?;
        let pct = if unit.contains('%') || n > 1.0 {
            n
        } else {
            n * 100.0
        };
        Some((pct / 200.0).clamp(0.0, 1.0) as f32)
    })
}

/// `IllusionRate` display is `0.5 * 20^v` Hz.
fn illusion_rate_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        Some(((n / 0.5).ln() / 20.0_f64.ln()).clamp(0.0, 1.0) as f32)
    })
}

// ---- Velvet-specific parsers -----------------------------------------

/// `VelvetDensity` display is `1500 + v * 1500` p/s.
fn velvet_density_parser() -> Parser {
    Arc::new(|s| {
        let (n, _) = parse_num_unit(s)?;
        Some(((n - 1500.0) / 1500.0).clamp(0.0, 1.0) as f32)
    })
}

/// `VelvetTone` display is "off" at 0, else `1 + v * 29` smp.
fn velvet_tone_parser() -> Parser {
    let f = custom_parser(|n, _| Some(((n - 1.0) / 29.0).clamp(0.0, 1.0) as f32));
    Arc::new(move |s| {
        if s.trim().eq_ignore_ascii_case("off") {
            Some(0.0)
        } else {
            f(s)
        }
    })
}

// ============================================================================
// Parameter groups
// ============================================================================
/// Input-stage parameters.
#[derive(Params)]
pub struct InputParams {
    #[id = "InputMix"]
    pub mix: FloatParam,
    #[id = "PreDelay"]
    pub predelay: FloatParam,
    #[id = "HighPass"]
    pub high_pass: FloatParam,
    #[id = "LowPass"]
    pub low_pass: FloatParam,
}

impl Default for InputParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            mix: p_norm(InputMix as usize),
            predelay: p_norm(PreDelay as usize),
            high_pass: p_norm(HighPass as usize),
            low_pass: p_norm(LowPass as usize),
        }
    }
}

/// Early-stage (multitap + diffusion) parameters.
#[derive(Params)]
pub struct EarlyParams {
    #[id = "TapEnabled"]
    pub tap_enabled: BoolParam,
    #[id = "TapCount"]
    pub tap_count: FloatParam,
    #[id = "TapLength"]
    pub tap_length: FloatParam,
    #[id = "TapGain"]
    pub tap_gain: FloatParam,
    #[id = "TapDecay"]
    pub tap_decay: FloatParam,
    #[id = "DiffusionEnabled"]
    pub diffusion_enabled: BoolParam,
    #[id = "DiffusionStages"]
    pub diffusion_stages: FloatParam,
    #[id = "DiffusionDelay"]
    pub diffusion_delay: FloatParam,
    #[id = "DiffusionFeedback"]
    pub diffusion_feedback: FloatParam,
}

impl Default for EarlyParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            tap_enabled: BoolParam::new("TapEnabled", DEFAULT_PARAMS[TapEnabled as usize] >= 0.5),
            tap_count: p_norm(TapCount as usize),
            tap_length: p_norm(TapLength as usize),
            tap_gain: p_norm(TapGain as usize),
            tap_decay: p_norm(TapDecay as usize),
            diffusion_enabled: BoolParam::new(
                "DiffusionEnabled",
                DEFAULT_PARAMS[DiffusionEnabled as usize] >= 0.5,
            ),
            diffusion_stages: p_norm(DiffusionStages as usize),
            diffusion_delay: p_norm(DiffusionDelay as usize),
            diffusion_feedback: p_norm(DiffusionFeedback as usize),
        }
    }
}

/// Late-stage (FDN delay lines + late diffusion) parameters.
#[derive(Params)]
pub struct LateParams {
    #[id = "LateDelayEnabled"]
    pub late_delay_enabled: BoolParam,
    #[id = "LineCount"]
    pub line_count: FloatParam,
    #[id = "LineDelay"]
    pub line_delay: FloatParam,
    #[id = "LineDecay"]
    pub line_decay: FloatParam,
    #[id = "LateDiffusionEnabled"]
    pub late_diffusion_enabled: BoolParam,
    #[id = "LateDiffusionStages"]
    pub late_diffusion_stages: FloatParam,
    #[id = "LateDiffusionDelay"]
    pub late_diffusion_delay: FloatParam,
    #[id = "LateDiffusionFeedback"]
    pub late_diffusion_feedback: FloatParam,
}

impl Default for LateParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            late_delay_enabled: BoolParam::new(
                "LateDelayEnabled",
                DEFAULT_PARAMS[LateDelayEnabled as usize] >= 0.5,
            ),
            line_count: p_norm(LineCount as usize),
            line_delay: p_norm(LineDelay as usize),
            line_decay: p_norm(LineDecay as usize),
            late_diffusion_enabled: BoolParam::new(
                "LateDiffusionEnabled",
                DEFAULT_PARAMS[LateDiffusionEnabled as usize] >= 0.5,
            ),
            late_diffusion_stages: p_norm(LateDiffusionStages as usize),
            late_diffusion_delay: p_norm(LateDiffusionDelay as usize),
            late_diffusion_feedback: p_norm(LateDiffusionFeedback as usize),
        }
    }
}

/// EQ parameters.
#[derive(Params)]
pub struct EqParams {
    /// Master enable. When off, the three per-stage enables
    /// (`LowShelfEnabled`, `HighShelfEnabled`, `CutoffEnabled`,
    /// parameters 44–46) are forced to `false` for the DSP engine,
    /// regardless of their individual stored values. The stored
    /// values are preserved in the parameters, so turning the
    /// master switch back on restores the user's per-stage
    /// selection.
    #[id = "EqEnabled"]
    pub enabled: BoolParam,

    #[id = "PostLowShelfGain"]
    pub low_shelf_gain: FloatParam,
    #[id = "PostLowShelfFrequency"]
    pub low_shelf_frequency: FloatParam,
    #[id = "PostHighShelfGain"]
    pub high_shelf_gain: FloatParam,
    #[id = "PostHighShelfFrequency"]
    pub high_shelf_frequency: FloatParam,
    #[id = "PostCutoffFrequency"]
    pub cutoff_frequency: FloatParam,
}

impl Default for EqParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            enabled: BoolParam::new("EqEnabled", true),
            low_shelf_gain: p_norm(PostLowShelfGain as usize),
            low_shelf_frequency: p_norm(PostLowShelfFrequency as usize),
            high_shelf_gain: p_norm(PostHighShelfGain as usize),
            high_shelf_frequency: p_norm(PostHighShelfFrequency as usize),
            cutoff_frequency: p_norm(PostCutoffFrequency as usize),
        }
    }
}

/// Modulation parameters.
#[derive(Params)]
pub struct ModulationParams {
    #[id = "EarlyDiffusionModAmount"]
    pub early_diffusion_mod_amount: FloatParam,
    #[id = "EarlyDiffusionModRate"]
    pub early_diffusion_mod_rate: FloatParam,
    #[id = "LineModAmount"]
    pub line_mod_amount: FloatParam,
    #[id = "LineModRate"]
    pub line_mod_rate: FloatParam,
    #[id = "LateDiffusionModAmount"]
    pub late_diffusion_mod_amount: FloatParam,
    #[id = "LateDiffusionModRate"]
    pub late_diffusion_mod_rate: FloatParam,
}

impl Default for ModulationParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            early_diffusion_mod_amount: p_norm(EarlyDiffusionModAmount as usize),
            early_diffusion_mod_rate: p_norm(EarlyDiffusionModRate as usize),
            line_mod_amount: p_norm(LineModAmount as usize),
            line_mod_rate: p_norm(LineModRate as usize),
            late_diffusion_mod_amount: p_norm(LateDiffusionModAmount as usize),
            late_diffusion_mod_rate: p_norm(LateDiffusionModRate as usize),
        }
    }
}

/// Seed parameters.
#[derive(Params)]
pub struct SeedParams {
    #[id = "TapSeed"]
    pub tap_seed: FloatParam,
    #[id = "DiffusionSeed"]
    pub diffusion_seed: FloatParam,
    #[id = "DelaySeed"]
    pub delay_seed: FloatParam,
    #[id = "PostDiffusionSeed"]
    pub post_diffusion_seed: FloatParam,
    #[id = "CrossSeed"]
    pub cross_seed: FloatParam,
}

impl Default for SeedParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            tap_seed: p_norm(TapSeed as usize),
            diffusion_seed: p_norm(DiffusionSeed as usize),
            delay_seed: p_norm(DelaySeed as usize),
            post_diffusion_seed: p_norm(PostDiffusionSeed as usize),
            cross_seed: p_norm(CrossSeed as usize),
        }
    }
}

/// Output mix parameters.
#[derive(Params)]
pub struct OutputParams {
    #[id = "DryOut"]
    pub dry_out: FloatParam,
    #[id = "PredelayOut"]
    pub predelay_out: FloatParam,
    #[id = "EarlyOut"]
    pub early_out: FloatParam,
    #[id = "MainOut"]
    pub main_out: FloatParam,
    #[id = "Width"]
    pub width: FloatParam,
}

impl Default for OutputParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            dry_out: p_norm(DryOut as usize),
            predelay_out: p_norm(PredelayOut as usize),
            early_out: p_norm(EarlyOut as usize),
            main_out: p_norm(MainOut as usize),
            width: p_norm(WidthOut as usize),
        }
    }
}

/// Boolean switch parameters.
#[derive(Params)]
pub struct SwitchParams {
    #[id = "HiPassEnabled"]
    pub hi_pass_enabled: BoolParam,
    #[id = "LowPassEnabled"]
    pub low_pass_enabled: BoolParam,
    #[id = "LowShelfEnabled"]
    pub low_shelf_enabled: BoolParam,
    #[id = "HighShelfEnabled"]
    pub high_shelf_enabled: BoolParam,
    #[id = "CutoffEnabled"]
    pub cutoff_enabled: BoolParam,
    #[id = "LateStageTap"]
    pub late_stage_tap: BoolParam,
    #[id = "Interpolation"]
    pub interpolation: BoolParam,
}

impl Default for SwitchParams {
    fn default() -> Self {
        use Parameter::*;
        Self {
            hi_pass_enabled: BoolParam::new(
                "HiPassEnabled",
                DEFAULT_PARAMS[HiPassEnabled as usize] >= 0.5,
            ),
            low_pass_enabled: BoolParam::new(
                "LowPassEnabled",
                DEFAULT_PARAMS[LowPassEnabled as usize] >= 0.5,
            ),
            low_shelf_enabled: BoolParam::new(
                "LowShelfEnabled",
                DEFAULT_PARAMS[LowShelfEnabled as usize] >= 0.5,
            ),
            high_shelf_enabled: BoolParam::new(
                "HighShelfEnabled",
                DEFAULT_PARAMS[HighShelfEnabled as usize] >= 0.5,
            ),
            cutoff_enabled: BoolParam::new(
                "CutoffEnabled",
                DEFAULT_PARAMS[CutoffEnabled as usize] >= 0.5,
            ),
            // `LateStageTap` is stored as a bool internally but its
            // semantics are pre/post, not off/on. Give the host a
            // custom display string so automation lanes and the
            // generic parameter list read correctly. The underlying
            // `bool` value is unchanged, so automation curves and
            // saved state from previous versions still work.
            late_stage_tap: BoolParam::new(
                "LateStageTap",
                DEFAULT_PARAMS[LateStageTap as usize] >= 0.5,
            )
            .with_value_to_string(Arc::new(|v| {
                if v {
                    "post".to_string()
                } else {
                    "pre".to_string()
                }
            })),
            interpolation: BoolParam::new(
                "Interpolation",
                DEFAULT_PARAMS[Interpolation as usize] >= 0.5,
            ),
        }
    }
}

/// Shimmer texture layer parameters.
#[derive(Params)]
pub struct ShimmerParams {
    #[id = "ShimmerMix"]
    pub mix: FloatParam,
    #[id = "ShimmerPitch"]
    pub pitch: FloatParam,
    #[id = "ShimmerFeedback"]
    pub feedback: FloatParam,
    #[id = "ShimmerLowCut"]
    pub low_cut: FloatParam,
    #[id = "ShimmerHighCut"]
    pub high_cut: FloatParam,
    #[id = "ShimmerEnabled"]
    pub enabled: BoolParam,
}

impl Default for ShimmerParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("ShimmerMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            pitch: FloatParam::new(
                "ShimmerPitch",
                1.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                let semis = ((v - 0.5) * 24.0).round() as i32;
                if semis >= 0 {
                    format!("+{} st", semis)
                } else {
                    format!("{} st", semis)
                }
            }))
            .with_string_to_value(shimmer_pitch_parser()),
            feedback: FloatParam::new(
                "ShimmerFeedback",
                0.6,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            low_cut: FloatParam::new(
                "ShimmerLowCut",
                0.2,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 20.0 + v * 1980.0)))
            .with_string_to_value(linear_parser(20.0, 1980.0)),
            high_cut: FloatParam::new(
                "ShimmerHighCut",
                0.6,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 200.0 + v * 15000.0)))
            .with_string_to_value(linear_parser(200.0, 15000.0)),
            enabled: BoolParam::new("ShimmerEnabled", false),
        }
    }
}

/// Mist texture layer parameters.
#[derive(Params)]
pub struct MistParams {
    #[id = "MistMix"]
    pub mix: FloatParam,
    #[id = "MistHP"]
    pub hp: FloatParam,
    #[id = "MistFeedback"]
    pub feedback: FloatParam,
    #[id = "MistDelay"]
    pub delay: FloatParam,
    #[id = "MistRate"]
    pub rate: FloatParam,
    #[id = "MistEnabled"]
    pub enabled: BoolParam,
}

impl Default for MistParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("MistMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            hp: FloatParam::new("MistHP", 0.1, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 100.0 + v * 2900.0)))
                .with_string_to_value(linear_parser(100.0, 2900.0)),
            feedback: FloatParam::new(
                "MistFeedback",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            delay: FloatParam::new("MistDelay", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 8.0 + v * 32.0)))
                .with_string_to_value(linear_parser(8.0, 32.0)),
            rate: FloatParam::new("MistRate", 0.25, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    let hz = 0.05 + v * 24.95;
                    if hz < 10.0 {
                        format!("{:.2} Hz", hz)
                    } else {
                        format!("{:.0} Hz", hz)
                    }
                }))
                .with_string_to_value(linear_parser(0.05, 24.95)),
            enabled: BoolParam::new("MistEnabled", false),
        }
    }
}

/// Drift texture layer parameters.
#[derive(Params)]
pub struct DriftParams {
    #[id = "DriftMix"]
    pub mix: FloatParam,
    #[id = "DriftFeedback"]
    pub feedback: FloatParam,
    #[id = "DriftDelay"]
    pub delay: FloatParam,
    #[id = "DriftRate"]
    pub rate: FloatParam,
    #[id = "DriftDepth"]
    pub depth: FloatParam,
    #[id = "DriftEnabled"]
    pub enabled: BoolParam,
}

impl Default for DriftParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("DriftMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            feedback: FloatParam::new(
                "DriftFeedback",
                0.3,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            delay: FloatParam::new("DriftDelay", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.1} ms", 5.0 + v * 20.0)))
                .with_string_to_value(linear_parser(5.0, 20.0)),
            rate: FloatParam::new("DriftRate", 0.3, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.2} Hz", 0.02 + v * 0.50)))
                .with_string_to_value(linear_parser(0.02, 0.50)),
            depth: FloatParam::new("DriftDepth", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.2} ms", v * 0.4)))
                .with_string_to_value(linear_parser(0.0, 0.4)),
            enabled: BoolParam::new("DriftEnabled", false),
        }
    }
}

/// Crystal texture layer parameters.
#[derive(Params)]
pub struct CrystalParams {
    #[id = "CrystalMix"]
    pub mix: FloatParam,
    #[id = "CrystalSize"]
    pub size: FloatParam,
    #[id = "CrystalDensity"]
    pub density: FloatParam,
    #[id = "CrystalFeedback"]
    pub feedback: FloatParam,
    #[id = "CrystalEnabled"]
    pub enabled: BoolParam,
}

impl Default for CrystalParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("CrystalMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            size: FloatParam::new(
                "CrystalSize",
                0.4,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 15.0 + v * 135.0)))
            .with_string_to_value(linear_parser(15.0, 135.0)),
            density: FloatParam::new(
                "CrystalDensity",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 20.0 + (1.0 - v) * 230.0)))
            .with_string_to_value(crystal_density_parser()),
            feedback: FloatParam::new(
                "CrystalFeedback",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            enabled: BoolParam::new("CrystalEnabled", false),
        }
    }
}

/// Scatter texture layer parameters.
#[derive(Params)]
pub struct ScatterParams {
    #[id = "ScatterMix"]
    pub mix: FloatParam,
    #[id = "ScatterSpread"]
    pub spread: FloatParam,
    #[id = "ScatterDensity"]
    pub density: FloatParam,
    #[id = "ScatterSpeed"]
    pub speed: FloatParam,
    #[id = "ScatterFeedback"]
    pub feedback: FloatParam,
    #[id = "ScatterEnabled"]
    pub enabled: BoolParam,
}

impl Default for ScatterParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("ScatterMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            spread: FloatParam::new(
                "ScatterSpread",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 30.0 + v * 370.0)))
            .with_string_to_value(linear_parser(30.0, 370.0)),
            density: FloatParam::new(
                "ScatterDensity",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                let interval_ms = 15.0 + (1.0 - v) * (400.0 - 15.0);
                let grains_per_sec = 1000.0 / interval_ms;
                if grains_per_sec < 10.0 {
                    format!("{:.1} grains/s", grains_per_sec)
                } else {
                    format!("{:.0} grains/s", grains_per_sec)
                }
            }))
            .with_string_to_value(scatter_density_parser()),
            speed: FloatParam::new(
                "ScatterSpeed",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 80.0 + (1.0 - v) * 1420.0)))
            .with_string_to_value(scatter_speed_parser()),
            feedback: FloatParam::new(
                "ScatterFeedback",
                0.3,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            enabled: BoolParam::new("ScatterEnabled", false),
        }
    }
}

/// Bloom texture layer parameters.
#[derive(Params)]
pub struct BloomParams {
    #[id = "BloomMix"]
    pub mix: FloatParam,
    #[id = "BloomRise"]
    pub rise: FloatParam,
    #[id = "BloomSize"]
    pub size: FloatParam,
    #[id = "BloomFeedback"]
    pub feedback: FloatParam,
    #[id = "BloomTone"]
    pub tone: FloatParam,
    #[id = "BloomEnabled"]
    pub enabled: BoolParam,
}

/// ILLUSION – granular cloud with pitched overtones.
///
/// Eight parameters, all stored as normalised 0..1 values on the
/// host side. The DSP maps them to their physical ranges internally.
#[derive(Params)]
pub struct IllusionParams {
    #[id = "IllusionSpark"]
    pub spark: FloatParam,
    #[id = "IllusionStill"]
    pub still: FloatParam,
    #[id = "IllusionAura"]
    pub aura: FloatParam,
    #[id = "IllusionVeil"]
    pub veil: FloatParam,
    #[id = "IllusionWide"]
    pub wide: FloatParam,
    #[id = "IllusionTint"]
    pub tint: FloatParam,
    #[id = "IllusionRate"]
    pub rate: FloatParam,
    #[id = "IllusionGrain"]
    pub grain: FloatParam,
    #[id = "IllusionEnabled"]
    pub enabled: BoolParam,
}

impl Default for IllusionParams {
    fn default() -> Self {
        Self {
            spark: FloatParam::new(
                "IllusionSpark",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            still: FloatParam::new(
                "IllusionStill",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                if v < 0.02 {
                    "scattered".to_string()
                } else if v > 0.98 {
                    "calm".to_string()
                } else {
                    format!("{:.0} %", v * 100.0)
                }
            }))
            .with_string_to_value(still_parser()),
            aura: FloatParam::new(
                "IllusionAura",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_step_size(1.0 / 48.0)
            .with_value_to_string(Arc::new(|v| {
                let semis = ((v - 0.5) * 48.0).round() as i32;
                if semis == 0 {
                    "unison".to_string()
                } else {
                    format!("{:+} st", semis)
                }
            }))
            .with_string_to_value(aura_parser()),
            veil: FloatParam::new(
                "IllusionVeil",
                0.4,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            wide: FloatParam::new(
                "IllusionWide",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                let w = v * 2.0;
                if w < 0.05 {
                    "mono".to_string()
                } else {
                    format!("{:.0} %", w * 100.0)
                }
            }))
            .with_string_to_value(wide_parser()),
            tint: FloatParam::new(
                "IllusionTint",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                format!("{:.0} Hz", 800.0 + v * (18000.0 - 800.0))
            }))
            .with_string_to_value(linear_parser(800.0, 17200.0)),
            rate: FloatParam::new(
                "IllusionRate",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                format!("{:.2} Hz", 0.5 * (10.0_f32 / 0.5).powf(v))
            }))
            .with_string_to_value(illusion_rate_parser()),
            grain: FloatParam::new(
                "IllusionGrain",
                0.4,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 30.0 + v * 270.0)))
            .with_string_to_value(linear_parser(30.0, 270.0)),
            enabled: BoolParam::new("IllusionEnabled", false),
        }
    }
}

impl Default for BloomParams {
    fn default() -> Self {
        Self {
            mix: FloatParam::new("BloomMix", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),
            rise: FloatParam::new("BloomRise", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    let ms = 50.0 + (1.0 - v) * (2000.0 - 50.0);
                    if ms < 1000.0 {
                        format!("{:.0} ms", ms)
                    } else {
                        format!("{:.2} s", ms / 1000.0)
                    }
                }))
                .with_string_to_value(bloom_rise_parser()),
            size: FloatParam::new("BloomSize", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 60.0 + v * (250.0 - 60.0))))
                .with_string_to_value(linear_parser(60.0, 190.0)),
            feedback: FloatParam::new(
                "BloomFeedback",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            tone: FloatParam::new("BloomTone", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    format!("{:.0} Hz", 2000.0 + v * (12000.0 - 2000.0))
                }))
                .with_string_to_value(linear_parser(2000.0, 10000.0)),
            enabled: BoolParam::new("BloomEnabled", false),
        }
    }
}

/// Velvet-Noise diffusion parameters.
#[derive(Params)]
pub struct VelvetParams {
    #[id = "VelvetDiffusion"]
    pub diffusion: FloatParam,
    #[id = "VelvetDensity"]
    pub density: FloatParam,
    #[id = "VelvetTone"]
    pub tone: FloatParam,
}

impl Default for VelvetParams {
    fn default() -> Self {
        Self {
            diffusion: FloatParam::new(
                "VelvetDiffusion",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),
            density: FloatParam::new(
                "VelvetDensity",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                format!("{:.0} p/s", 1500.0 + v * (3000.0 - 1500.0))
            }))
            .with_string_to_value(velvet_density_parser()),
            tone: FloatParam::new("VelvetTone", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    const MAX_RRS_WIDTH: f32 = 30.0;
                    let width = 1.0 + v * (MAX_RRS_WIDTH - 1.0);
                    if v < 0.02 {
                        "off".to_string()
                    } else {
                        format!("{:.0} smp", width)
                    }
                }))
                .with_string_to_value(velvet_tone_parser()),
        }
    }
}

/// FFDN engine parameters.
///
/// These are only active when the ENGINE card's switch is set to
/// FFDN; when CloudSeed is selected, the values are stored but not
/// forwarded to the audio thread.
#[derive(Params)]
pub struct FfdnParams {
    #[id = "UseFfdn"]
    pub use_ffdn: BoolParam,

    #[id = "FfdnSize"]
    pub size: FloatParam,

    #[id = "FfdnDecay"]
    pub decay: FloatParam,

    #[id = "FfdnDamping"]
    pub damping: FloatParam,

    #[id = "FfdnSpread"]
    pub spread: FloatParam,

    /// Modulation depth. 0 = off, 3 ms = noticeable chorus.
    #[id = "FfdnModAmt"]
    pub mod_amount: FloatParam,

    /// Modulation rate. 0.1 Hz = very slow, 5 Hz = chorus-like.
    #[id = "FfdnModRate"]
    pub mod_rate: FloatParam,

    /// Feedback matrix type.
    /// 0.0 = Householder (dense), 1.0 = Velvet (sparse).
    #[id = "FfdnMatrix"]
    pub matrix_type: FloatParam,

    /// Bass RT60 multiplier. `2^((v - 0.5) * 2)`.
    #[id = "FfdnBassMult"]
    pub bass_mult: FloatParam,

    /// Bass crossover frequency.
    #[id = "FfdnBassFreq"]
    pub bass_freq: FloatParam,

    /// Treble RT60 multiplier.
    #[id = "FfdnTrebleMult"]
    pub treble_mult: FloatParam,

    /// Treble crossover frequency.
    #[id = "FfdnTrebleFreq"]
    pub treble_freq: FloatParam,

    /// Input-diffusion amount (0..1). 0 = bypass (bit-identical),
    /// 1 = strong smoothing of the initial transient.
    #[id = "FfdnDiffusion"]
    pub diffusion: FloatParam,

    // ============================================================
    // FFDN CHARACTER
    // ============================================================
    /// Cross-feed between the L and R networks (0..1). 0 = fully
    /// independent stereo, 0.5 = mono sum, 1.0 = swapped channels.
    #[id = "FfdnCross"]
    pub cross: FloatParam,

    /// Soft saturation in the feedback loop (0..1).
    #[id = "Saturation"]
    pub drive: FloatParam,

    /// Crossover of the tilt filter (Hz).
    #[id = "FfdnTiltFreq"]
    pub tilt_freq: FloatParam,

    /// Spectral tilt. 0.0 = bass-heavy, 0.5 = flat, 1.0 = treble-heavy.
    #[id = "FfdnTiltAmt"]
    pub tilt_amount: FloatParam,

    /// Early-reflection blend (0..1).
    #[id = "FfdnErLevel"]
    pub er_level: FloatParam,

    /// Enable switches for the three CHARACTER stages.
    #[id = "SaturationEnabled"]
    pub drive_enabled: BoolParam,
    #[id = "FfdnTiltEnabled"]
    pub tilt_enabled: BoolParam,
    #[id = "FfdnErEnabled"]
    pub er_enabled: BoolParam,

    // ============================================================
    // FFDN NETWORK
    // ============================================================
    /// Number of active delay lines per FFDN network, 4..16.
    #[id = "FfdnLines"]
    pub lines: FloatParam,

    /// Input distribution density, 0..1.
    #[id = "FfdnDensity"]
    pub density: FloatParam,

    /// L/R network delay offset amount, 0..1.
    #[id = "FfdnDecorr"]
    pub decorr: FloatParam,

    // ============================================================
    // FFDN FILTER
    // ============================================================
    /// Loop high-pass cutoff (Hz). 20 Hz is neutral.
    #[id = "FfdnLoopHP"]
    pub loop_hp: FloatParam,

    /// Loop low-pass cutoff (Hz). 20 kHz is neutral.
    #[id = "FfdnLoopLP"]
    pub loop_lp: FloatParam,

    /// Mid-band emphasis (0..1). 0 is neutral.
    #[id = "FfdnMidFocus"]
    pub mid_focus: FloatParam,

    // ============================================================
    // FFDN DYNAMICS
    // ============================================================
    /// Attack envelope amount (0..1). 0 is neutral.
    #[id = "FfdnAttack"]
    pub attack: FloatParam,

    /// Ducking amount (0..1). 0 is neutral.
    #[id = "FfdnDucking"]
    pub ducking: FloatParam,

    /// Gate threshold (0..1). 0 is neutral.
    #[id = "FfdnGate"]
    pub gate: FloatParam,

    #[id = "FfdnMatrixMod"]
    pub matrix_mod: FloatParam,

    #[id = "FfdnMatrixRate"]
    pub matrix_rate: FloatParam,

    // ============================================================
    // FFDN CARD MASTER ENABLES
    // ============================================================
    //
    // When a card's switch is off, the audio thread pushes neutral
    // values for that card's parameters to the DSP, and the UI greys
    // the card out. The user's stored parameter values are preserved
    // so toggling the switch back on restores the exact previous
    // state. This mirrors the master-EQ-switch pattern used on the
    // CloudSeed page.
    #[id = "FfdnSpaceEnabled"]
    pub space_enabled: BoolParam,
    #[id = "FfdnNetworkEnabled"]
    pub network_enabled: BoolParam,
    #[id = "FfdnCharacterEnabled"]
    pub character_enabled: BoolParam,
    #[id = "FfdnShelvesEnabled"]
    pub shelves_enabled: BoolParam,
    #[id = "FfdnModulationEnabled"]
    pub modulation_enabled: BoolParam,
    #[id = "FfdnFilterEnabled"]
    pub filter_enabled: BoolParam,
    #[id = "FfdnDynamicsEnabled"]
    pub dynamics_enabled: BoolParam,
}

impl Default for FfdnParams {
    fn default() -> Self {
        Self {
            use_ffdn: BoolParam::new("UseFfdn", false),

            size: FloatParam::new("FfdnSize", 0.23, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} ms", 5.0 + v * 195.0)))
                .with_string_to_value(linear_parser(5.0, 195.0)),

            decay: FloatParam::new("FfdnDecay", 0.05, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    let s = 0.1 + v * 59.9;
                    if s < 1.0 {
                        format!("{:.0} ms", s * 1000.0)
                    } else {
                        format!("{:.2} s", s)
                    }
                }))
                .with_string_to_value(ffdn_decay_parser()),

            damping: FloatParam::new(
                "FfdnDamping",
                0.385,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 500.0 + v * 19500.0)))
            .with_string_to_value(linear_parser(500.0, 19500.0)),

            spread: FloatParam::new("FfdnSpread", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),

            mod_amount: FloatParam::new(
                "FfdnModAmt",
                0.167,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.2} ms", v * 3.0)))
            .with_string_to_value(linear_parser(0.0, 3.0)),

            mod_rate: FloatParam::new(
                "FfdnModRate",
                0.122,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.2} Hz", 0.1 + v * 4.9)))
            .with_string_to_value(linear_parser(0.1, 4.9)),

            matrix_type: FloatParam::new(
                "FfdnMatrix",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_step_size(1.0)
            .with_value_to_string(Arc::new(|v| {
                if v < 0.5 {
                    "House".to_string()
                } else {
                    "Velvet".to_string()
                }
            }))
            .with_string_to_value(matrix_parser()),

            bass_mult: FloatParam::new(
                "FfdnBassMult",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                format!("{:.2}x", 2.0_f32.powf((v - 0.5) * 2.0))
            }))
            .with_string_to_value(custom_parser(|n, _| {
                Some((n.log2() / 2.0 + 0.5).clamp(0.0, 1.0) as f32)
            })),

            bass_freq: FloatParam::new(
                "FfdnBassFreq",
                0.537,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 50.0 * 20.0_f32.powf(v))))
            .with_string_to_value(custom_parser(|n, _| {
                Some(((n / 50.0).ln() / 20.0_f64.ln()).clamp(0.0, 1.0) as f32)
            })),

            treble_mult: FloatParam::new(
                "FfdnTrebleMult",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| {
                format!("{:.2}x", 2.0_f32.powf((v - 0.5) * 2.0))
            }))
            .with_string_to_value(custom_parser(|n, _| {
                Some((n.log2() / 2.0 + 0.5).clamp(0.0, 1.0) as f32)
            })),

            treble_freq: FloatParam::new(
                "FfdnTrebleFreq",
                0.512,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 1000.0 * 15.0_f32.powf(v))))
            .with_string_to_value(custom_parser(|n, _| {
                Some(((n / 1000.0).ln() / 15.0_f64.ln()).clamp(0.0, 1.0) as f32)
            })),

            diffusion: FloatParam::new(
                "FfdnDiffusion",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            cross: FloatParam::new("FfdnCross", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),

            drive: FloatParam::new("Saturation", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),

            tilt_freq: FloatParam::new(
                "FfdnTiltFreq",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} Hz", 100.0 * 100.0_f32.powf(v))))
            .with_string_to_value(custom_parser(|n, _| {
                Some(((n / 100.0).ln() / 100.0_f64.ln()).clamp(0.0, 1.0) as f32)
            })),

            tilt_amount: FloatParam::new(
                "FfdnTiltAmt",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:+.1} dB", (v - 0.5) * 12.0)))
            .with_string_to_value(tilt_amount_parser()),

            er_level: FloatParam::new(
                "FfdnErLevel",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            drive_enabled: BoolParam::new("SaturationEnabled", false),
            tilt_enabled: BoolParam::new("FfdnTiltEnabled", false),
            er_enabled: BoolParam::new("FfdnErEnabled", false),

            lines: FloatParam::new(
                "FfdnLines",
                0.333,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_step_size(1.0 / 12.0)
            .with_value_to_string(Arc::new(|v| {
                let n = 4 + (v * 12.0).round() as i32;
                format!("{}", n.clamp(4, 16))
            }))
            .with_string_to_value(ffdn_lines_parser()),

            density: FloatParam::new(
                "FfdnDensity",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            decorr: FloatParam::new("FfdnDecorr", 0.5, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.1} %", 1.0 + v * 6.0)))
                .with_string_to_value(linear_parser(1.0, 6.0)),

            loop_hp: FloatParam::new("FfdnLoopHP", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    if v < 0.005 {
                        "off".to_string()
                    } else {
                        format!("{:.0} Hz", 20.0 * (500.0_f32 / 20.0).powf(v))
                    }
                }))
                .with_string_to_value(loop_hp_parser()),

            loop_lp: FloatParam::new("FfdnLoopLP", 1.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| {
                    if v > 0.995 {
                        "off".to_string()
                    } else {
                        format!("{:.0} Hz", 2000.0 * (20000.0_f32 / 2000.0).powf(v))
                    }
                }))
                .with_string_to_value(loop_lp_parser()),

            mid_focus: FloatParam::new(
                "FfdnMidFocus",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            attack: FloatParam::new("FfdnAttack", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),

            ducking: FloatParam::new(
                "FfdnDucking",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            gate: FloatParam::new("FfdnGate", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
                .with_string_to_value(percent_parser()),

            matrix_mod: FloatParam::new(
                "FfdnMatrixMod",
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.0} %", v * 100.0)))
            .with_string_to_value(percent_parser()),

            matrix_rate: FloatParam::new(
                "FfdnMatrixRate",
                0.5,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            )
            .with_value_to_string(Arc::new(|v| format!("{:.2} Hz", 0.01 + v * 1.99)))
            .with_string_to_value(linear_parser(0.01, 1.99)),

            space_enabled: BoolParam::new("FfdnSpaceEnabled", true),
            network_enabled: BoolParam::new("FfdnNetworkEnabled", true),
            character_enabled: BoolParam::new("FfdnCharacterEnabled", true),
            shelves_enabled: BoolParam::new("FfdnShelvesEnabled", true),
            modulation_enabled: BoolParam::new("FfdnModulationEnabled", true),
            filter_enabled: BoolParam::new("FfdnFilterEnabled", true),
            dynamics_enabled: BoolParam::new("FfdnDynamicsEnabled", true),
        }
    }
}

// ============================================================================
// Global parameters
// ============================================================================

/// Global (bypass / freeze) parameters.
#[derive(Params)]
pub struct GlobalParams {
    #[id = "bypass"]
    pub bypass: BoolParam,
    #[id = "freeze"]
    pub freeze: BoolParam,
}

impl Default for GlobalParams {
    fn default() -> Self {
        Self {
            bypass: BoolParam::new("Bypass", false).make_bypass(),
            freeze: BoolParam::new("Freeze", false),
        }
    }
}

// ============================================================================
// Top-level parameters struct
// ============================================================================

#[derive(Params)]
pub struct PejvakRvbParams {
    #[nested(group = "Input")]
    pub input: InputParams,

    #[nested(group = "Early")]
    pub early: EarlyParams,

    #[nested(group = "Late")]
    pub late: LateParams,

    #[nested(group = "EQ")]
    pub eq: EqParams,

    #[nested(group = "Modulation")]
    pub modulation: ModulationParams,

    #[nested(group = "Seeds")]
    pub seeds: SeedParams,

    #[nested(group = "Output")]
    pub output: OutputParams,

    #[nested(group = "Switches")]
    pub switches: SwitchParams,

    #[nested(group = "Global")]
    pub global: GlobalParams,

    #[nested(group = "Texture Shimmer")]
    pub shimmer: ShimmerParams,

    #[nested(group = "Texture Mist")]
    pub mist: MistParams,

    #[nested(group = "Texture Drift")]
    pub drift: DriftParams,

    #[nested(group = "Texture Crystal")]
    pub crystal: CrystalParams,

    #[nested(group = "Texture Scatter")]
    pub scatter: ScatterParams,

    #[nested(group = "Texture Bloom")]
    pub bloom: BloomParams,

    #[nested(group = "Illusion")]
    pub illusion: IllusionParams,

    #[nested(group = "Velvet")]
    pub velvet: VelvetParams,
    /// Texture chain order, packed one byte per slot. Persisted so a
    /// reloaded host project restores the user's layer arrangement
    /// instead of silently reverting to the default order.
    #[persist = "texture_order"]
    pub texture_order: Arc<AtomicU64>,

    #[nested(group = "FFDN")]
    pub ffdn: FfdnParams,

    #[cfg(feature = "gui-egui")]
    pub reset_requested: Arc<AtomicBool>,

    #[cfg(feature = "gui-egui")]
    #[persist = "is_light_theme"]
    pub is_light_theme: Arc<AtomicBool>,

    #[cfg(feature = "gui-egui")]
    #[persist = "show_popups"]
    pub show_popups: Arc<AtomicBool>,

    #[cfg(feature = "gui-egui")]
    #[persist = "current_preset"]
    pub current_preset: Arc<std::sync::Mutex<String>>,

    #[cfg(feature = "gui-egui")]
    pub plugin_active: Arc<AtomicBool>,

    /// Persisted editor window size (width, height), in physical pixels.
    #[cfg(feature = "gui-egui")]
    #[persist = "editor_size"]
    pub editor_size: Arc<std::sync::Mutex<(u32, u32)>>,

    /// Per-instance state for the Save/Load preset dialog. This must not be
    /// process-global: a DAW hosts several plugin instances in one process,
    /// and a shared slot would route one instance's chosen path to another.
    #[cfg(feature = "gui-egui")]
    pub preset_dialog: Arc<std::sync::Mutex<editor::xml::PresetDialogState>>,

    /// The host's editor callbacks, installed by `PejvakEditor::spawn`.
    ///
    /// The Size menu needs this to ask the host to resize the plugin *frame*.
    /// `ViewportCommand::InnerSize` only resizes our own child window, which
    /// is why the frame never changed in FL Studio.
    #[cfg(feature = "gui-egui")]
    pub host_callbacks:
        Arc<std::sync::Mutex<Option<Arc<std::sync::Mutex<editor::HostCallbacksHandle>>>>>,

    /// 1 = CLAP, 2 = VST3, 0 = unknown. Set in `NiceEguiApp::build()`.
    /// CLAP hosts require `gui.request_resize` on their GUI thread, VST3's
    /// wrapper marshals it from a worker; the resize path branches on this.
    #[cfg(feature = "gui-egui")]
    pub plugin_api: Arc<std::sync::atomic::AtomicU8>,

    /// UI scale chosen in the Size menu, in percent. The UI is scaled inside
    /// the frame the host gave us, so this works in every DAW and format
    /// without ever asking the host to resize its window.
    #[cfg(feature = "gui-egui")]
    #[persist = "ui_scale_pct"]
    pub ui_scale_pct: Arc<std::sync::atomic::AtomicU32>,

    /// Size requested by the Size menu, pending the host applying it. Kept as
    /// the only valid size in `resize_hint()` so the host cannot resize the
    /// window by dragging an edge or corner.
    #[cfg(feature = "gui-egui")]
    pub pending_size: Arc<std::sync::Mutex<Option<(u32, u32)>>>,

    /// The only window size the host may use. Set from the persisted size when
    /// the editor opens and updated *only* by the Size menu. `resize_hint()`
    /// reports it as min == max, so hosts clamp edge/corner drags back to it.
    /// It deliberately does not follow `editor_size` (which changes on every
    /// host resize) -- following it made the host chase a moving target and
    /// hang.
    #[cfg(feature = "gui-egui")]
    pub fixed_size: Arc<std::sync::Mutex<Option<(u32, u32)>>>,

    /// True only for a moment after the Size menu asks for a new size.
    /// `resize_hint()` reports `can_resize` = this flag, so the host draws no
    /// resize handles on the window's edges while the plugin is idle.
    #[cfg(feature = "gui-egui")]
    pub resize_active: Arc<std::sync::atomic::AtomicBool>,

    /// Monotonic token for Size-menu resize requests. A timeout thread only
    /// clears `resize_active` / `pending_size` while its token is still the
    /// current one, so an older timeout can never cancel a newer request.
    #[cfg(feature = "gui-egui")]
    pub resize_generation: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for PejvakRvbParams {
    fn default() -> Self {
        #[cfg(feature = "gui-egui")]
        let editor_size = {
            // Read the global default size from the config file. Without one,
            // start from the DPI-aware physical default so HiDPI first runs are
            // the same visual size as 1x runs.
            let mut size = editor::default_window_size();
            if let Some(dir) = editor::xml::user_presets_dir() {
                let path = dir.join("window_size.cfg");
                if let Ok(content) = std::fs::read_to_string(path) {
                    let parts: Vec<&str> = content.split('x').collect();
                    if parts.len() == 2 {
                        if let (Ok(w), Ok(h)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                            // Guard against a corrupted or hand-edited config:
                            // an absurd size makes hosts misbehave.
                            size = (
                                w.clamp(550, 7680),
                                h.clamp(285, 4320),
                            );
                        }
                    }
                }
            }
            size
        };

        Self {
            input: InputParams::default(),
            early: EarlyParams::default(),
            late: LateParams::default(),
            eq: EqParams::default(),
            modulation: ModulationParams::default(),
            seeds: SeedParams::default(),
            output: OutputParams::default(),
            switches: SwitchParams::default(),
            global: GlobalParams::default(),
            shimmer: ShimmerParams::default(),
            mist: MistParams::default(),
            drift: DriftParams::default(),
            crystal: CrystalParams::default(),
            scatter: ScatterParams::default(),
            bloom: BloomParams::default(),
            illusion: IllusionParams::default(),
            velvet: VelvetParams::default(),
            ffdn: FfdnParams::default(),
            texture_order: Arc::new(AtomicU64::new(DEFAULT_TEXTURE_ORDER_PACKED)),
            #[cfg(feature = "gui-egui")]
            reset_requested: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "gui-egui")]
            is_light_theme: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "gui-egui")]
            show_popups: Arc::new(AtomicBool::new(true)),
            #[cfg(feature = "gui-egui")]
            current_preset: Arc::new(std::sync::Mutex::new("Init".to_string())),
            #[cfg(feature = "gui-egui")]
            plugin_active: Arc::new(AtomicBool::new(true)),
            #[cfg(feature = "gui-egui")]
            editor_size: Arc::new(std::sync::Mutex::new(editor_size)),
            #[cfg(feature = "gui-egui")]
            preset_dialog: Arc::new(std::sync::Mutex::new(
                editor::xml::PresetDialogState::default(),
            )),
            #[cfg(feature = "gui-egui")]
            host_callbacks: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(feature = "gui-egui")]
            plugin_api: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            #[cfg(feature = "gui-egui")]
            ui_scale_pct: Arc::new(std::sync::atomic::AtomicU32::new(100)),
            #[cfg(feature = "gui-egui")]
            pending_size: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(feature = "gui-egui")]
            fixed_size: Arc::new(std::sync::Mutex::new(Some(editor_size))),
            #[cfg(feature = "gui-egui")]
            resize_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(feature = "gui-egui")]
            resize_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }
}

impl PejvakRvbParams {
    /// Returns the normalised (0..1) value for parameter index `i`.
    pub fn normalized(&self, i: usize) -> f64 {
        use Parameter::*;
        let p = match Parameter::from_index(i) {
            Some(p) => p,
            None => return 0.0,
        };
        let v: f64 = match p {
            InputMix => self.input.mix.value() as f64,
            PreDelay => self.input.predelay.value() as f64,
            HighPass => self.input.high_pass.value() as f64,
            LowPass => self.input.low_pass.value() as f64,
            TapEnabled => bool_to_f64(self.early.tap_enabled.value()),
            TapCount => self.early.tap_count.value() as f64,
            TapLength => self.early.tap_length.value() as f64,
            TapGain => self.early.tap_gain.value() as f64,
            TapDecay => self.early.tap_decay.value() as f64,
            DiffusionEnabled => bool_to_f64(self.early.diffusion_enabled.value()),
            DiffusionStages => self.early.diffusion_stages.value() as f64,
            DiffusionDelay => self.early.diffusion_delay.value() as f64,
            DiffusionFeedback => self.early.diffusion_feedback.value() as f64,
            LateDelayEnabled => bool_to_f64(self.late.late_delay_enabled.value()),
            LineCount => self.late.line_count.value() as f64,
            LineDelay => self.late.line_delay.value() as f64,
            LineDecay => self.late.line_decay.value() as f64,
            LateDiffusionEnabled => bool_to_f64(self.late.late_diffusion_enabled.value()),
            LateDiffusionStages => self.late.late_diffusion_stages.value() as f64,
            LateDiffusionDelay => self.late.late_diffusion_delay.value() as f64,
            LateDiffusionFeedback => self.late.late_diffusion_feedback.value() as f64,
            PostLowShelfGain => self.eq.low_shelf_gain.value() as f64,
            PostLowShelfFrequency => self.eq.low_shelf_frequency.value() as f64,
            PostHighShelfGain => self.eq.high_shelf_gain.value() as f64,
            PostHighShelfFrequency => self.eq.high_shelf_frequency.value() as f64,
            PostCutoffFrequency => self.eq.cutoff_frequency.value() as f64,
            EarlyDiffusionModAmount => self.modulation.early_diffusion_mod_amount.value() as f64,
            EarlyDiffusionModRate => self.modulation.early_diffusion_mod_rate.value() as f64,
            LineModAmount => self.modulation.line_mod_amount.value() as f64,
            LineModRate => self.modulation.line_mod_rate.value() as f64,
            LateDiffusionModAmount => self.modulation.late_diffusion_mod_amount.value() as f64,
            LateDiffusionModRate => self.modulation.late_diffusion_mod_rate.value() as f64,
            TapSeed => self.seeds.tap_seed.value() as f64,
            DiffusionSeed => self.seeds.diffusion_seed.value() as f64,
            DelaySeed => self.seeds.delay_seed.value() as f64,
            PostDiffusionSeed => self.seeds.post_diffusion_seed.value() as f64,
            CrossSeed => self.seeds.cross_seed.value() as f64,
            DryOut => self.output.dry_out.value() as f64,
            PredelayOut => self.output.predelay_out.value() as f64,
            EarlyOut => self.output.early_out.value() as f64,
            MainOut => self.output.main_out.value() as f64,
            WidthOut => self.output.width.value() as f64,
            HiPassEnabled => bool_to_f64(self.switches.hi_pass_enabled.value()),
            LowPassEnabled => bool_to_f64(self.switches.low_pass_enabled.value()),
            LowShelfEnabled => bool_to_f64(self.switches.low_shelf_enabled.value()),
            HighShelfEnabled => bool_to_f64(self.switches.high_shelf_enabled.value()),
            CutoffEnabled => bool_to_f64(self.switches.cutoff_enabled.value()),
            LateStageTap => bool_to_f64(self.switches.late_stage_tap.value()),
            Interpolation => bool_to_f64(self.switches.interpolation.value()),
        };
        if i == 12 {
            v.min(DIFFUSION_FEEDBACK_CAP)
        } else {
            v
        }
    }
}

// ============================================================================
// Plugin
// ============================================================================

pub struct PejvakRvbPlugin {
    params: Arc<PejvakRvbParams>,
    engine: Option<ReverbController>,
    sample_rate: f32,
    idle: TailIdle,
    last_pushed: [f64; PARAM_COUNT],
    last_tex: [f64; TEX_COUNT],
    /// Cache of the last FFDN parameter values pushed into the DSP
    /// core. Layout:
    ///   [0] use_ffdn (0.0/1.0)
    ///   [1] size_ms
    ///   [2] decay_sec
    ///   [3] damping_hz
    ///   [4] spread
    ///   [5] mod_amount_ms
    ///   [6] mod_rate_hz
    ///   [7] matrix_type (0.0 House / 1.0 Velvet)
    ///   [8] bass_mult
    ///   [9] treble_mult
    ///   [10] bass_freq
    ///   [11] treble_freq
    ///   [12] diffusion
    ///   -- FFDN CHARACTER --
    ///   [13] cross
    ///   [14] drive
    ///   [15] tilt_freq_hz
    ///   [16] tilt_amount
    ///   [17] er_level
    ///   [18] drive_enabled (0.0/1.0)
    ///   [19] tilt_enabled (0.0/1.0)
    ///   [20] er_enabled (0.0/1.0)
    ///   -- FFDN NETWORK / FILTER / DYNAMICS --
    ///   [21] lines (4..16 as f64)
    ///   [22] density
    ///   [23] decorr
    ///   [24] loop_hp_hz
    ///   [25] loop_lp_hz
    ///   [26] mid_focus
    ///   [27] attack
    ///   [28] ducking
    ///   [29] gate
    ///   [30] matrix_mod
    ///   [31] matrix_rate
    last_ffdn: [f64; 32],
    /// Cache of the last texture-order value actually pushed into the
    /// DSP core.
    last_order_packed: u64,
    /// Cache of the last ILLUSION parameter values pushed into the DSP
    /// core. Layout: [mix, rate, steps, octaves, scale, random, grain,
    /// feedback].
    last_illusion: [f64; 8],
    /// Number of panics caught by `process`'s safety net. The first
    /// strike wipes the DSP state and continues; a second strike
    /// latches `engine_dead`.
    panic_strikes: usize,
    /// Latched after a second caught panic: `process` outputs silence
    /// and skips the DSP entirely, so a repeating panic can neither
    /// keep corrupting the output nor hammer the audio thread with
    /// panic-hook stderr writes. Cleared by `activate`/`reset`.
    engine_dead: bool,
}

impl Default for PejvakRvbPlugin {
    fn default() -> Self {
        #[cfg(feature = "diag-log")]
        crate::diag::init_marker();
        Self {
            params: Arc::new(PejvakRvbParams::default()),
            engine: None,
            sample_rate: 48_000.0,
            idle: TailIdle::new(),
            last_pushed: [f64::NAN; PARAM_COUNT],
            last_tex: [f64::NAN; TEX_COUNT],
            last_order_packed: u64::MAX,
            last_illusion: [f64::NAN; 8],
            last_ffdn: [f64::NAN; 32],
            panic_strikes: 0,
            engine_dead: false,
        }
    }
}

impl Plugin for PejvakRvbPlugin {
    const NAME: &'static str = "PEJVAK RVB";
    // Brand, not author. The individual developer is credited in
    // Cargo.toml `authors`, the LICENSE file, and the About modal.
    const VENDOR: &'static str = "Pejvak DSP";
    const URL: &'static str = "https://pejvak-dsp.github.io";
    const EMAIL: &'static str = "info@pejvakdsp.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: NonZeroU32::new(2),
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    const MIDI_INPUT: MidiConfig = MidiConfig::None;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::None;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    #[cfg(feature = "gui-egui")]
    type Editor = editor::PejvakEditor;

    #[cfg(not(feature = "gui-egui"))]
    type Editor = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    #[cfg(feature = "gui-egui")]
    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Self::Editor> {
        editor::create_editor(self.params.clone())
    }

    fn task_executor(&mut self) -> TaskExecutor<Self> {
        Box::new(|_| {})
    }

    fn activate(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl ActivateContext<Self>,
    ) -> bool {
        self.sample_rate = buffer_config.sample_rate;
        #[cfg(feature = "diag-log")]
        crate::diag::log(&format!(
            "ACTIVATE sr={} buffer_size={}",
            buffer_config.sample_rate,
            fdn_reverb_core::cloudseed::BUFFER_SIZE
        ));
        self.idle = TailIdle::new();
        // A fresh engine is a clean slate: re-arm the panic safety net.
        self.panic_strikes = 0;
        self.engine_dead = false;

        #[cfg(feature = "gui-egui")]
        self.params.plugin_active.store(true, Ordering::Relaxed);

        #[cfg(feature = "gui-egui")]
        crate::manual::init();

        let ctrl = ReverbController::new(buffer_config.sample_rate as i32);
        self.engine = Some(ctrl);

        self.last_pushed = [f64::NAN; PARAM_COUNT];
        self.last_tex = [f64::NAN; TEX_COUNT];
        self.last_order_packed = u64::MAX;

        self.last_illusion = [f64::NAN; 8];
        self.last_ffdn = [f64::NAN; 32];

        true
    }

    fn reset(&mut self) {
        if let Some(e) = &mut self.engine {
            e.clear_buffers();
        }
        self.idle = TailIdle::new();
        // The host explicitly asked for a state reset — give a
        // latched-off engine a fresh chance too.
        self.panic_strikes = 0;
        self.engine_dead = false;
    }

    /// Called by the host when the plugin is taken offline
    /// (DAW "disable" / "deactivate" action, project close, etc.).
    ///
    /// We do not do any DSP cleanup here — `clear_buffers` on a
    /// re-enable is not needed because the host guarantees that the
    /// next `activate()` will rebuild the engine. We only flip the
    /// shared flag so the editor can show its disabled overlay.
    fn deactivate(&mut self) {
        #[cfg(feature = "gui-egui")]
        self.params.plugin_active.store(false, Ordering::Relaxed);
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _aux: &mut AuxiliaryBuffers,
        _context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        if self.params.global.bypass.value() {
            return ProcessStatus::Normal;
        }

        if self.engine_dead {
            // Two strikes latched: output silence and skip the DSP
            // entirely so the repeating panic can't degrade the host's
            // audio thread any further.
            for ch in buffer.as_slice() {
                ch.fill(0.0);
            }
            return ProcessStatus::Normal;
        }

        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.process_inner(buffer)));

        match result {
            Ok(status) => status,
            Err(_) => {
                #[cfg(feature = "diag-log")]
                crate::diag::log(&format!("PANIC strike={}", self.panic_strikes + 1));
                self.panic_strikes += 1;
                // First strike: wipe every DSP buffer and force a clean
                // re-push of all parameters, then keep running — a
                // one-off panic should not kill the plugin. (The
                // default panic hook writes to stderr on the audio
                // thread; the two-strike latch bounds that to at most
                // two writes per engine lifetime.) Second strike:
                // latch to permanent silence.
                if let Some(e) = &mut self.engine {
                    e.clear_buffers();
                }
                self.last_pushed = [f64::NAN; PARAM_COUNT];
                self.last_tex = [f64::NAN; TEX_COUNT];
                self.last_order_packed = u64::MAX;
                self.last_illusion = [f64::NAN; 8];
                self.last_ffdn = [f64::NAN; 32];
                self.idle = TailIdle::new();
                if self.panic_strikes >= 2 {
                    self.engine_dead = true;
                }
                for ch in buffer.as_slice() {
                    ch.fill(0.0);
                }
                ProcessStatus::Normal
            }
        }
    }

    fn filter_state(_state: &mut PluginState) {}
}

// ============================================================================
// Real-time processing body (guarded by catch_unwind above)
// ============================================================================

impl PejvakRvbPlugin {
    fn process_inner(&mut self, buffer: &mut Buffer) -> ProcessStatus {
        let ctrl = match &mut self.engine {
            Some(e) => e,
            None => return ProcessStatus::Normal,
        };

        // ---- Preset-change reset ---------------------------------------
        // When the editor loads a preset it sets this flag. We act on it
        // here, on the audio thread, by clearing the DSP engine's internal
        // buffers (reverb tail, feedback loops, delay lines) so the
        // previous preset's sound is cut off immediately and cannot
        // bleed into the new one.
        //
        // We also invalidate the parameter cache so the next push loop
        // re-sends every value to the fresh engine, regardless of what
        // the previous preset's values were.
        #[cfg(feature = "gui-egui")]
        if self.params.reset_requested.swap(false, Ordering::Relaxed) {
            ctrl.clear_buffers();
            self.last_pushed = [f64::NAN; PARAM_COUNT];
            self.last_tex = [f64::NAN; TEX_COUNT];
            self.last_order_packed = u64::MAX;
            self.last_illusion = [f64::NAN; 8];
            self.last_ffdn = [f64::NAN; 32];
            self.idle = TailIdle::new();
        }

        // ---- Engine selection ---------------------------------------------
        // Do this BEFORE the Smart Idle early-return. A host that is stopped
        // (or feeding silence) never reaches the DSP body, so a change of
        // `use_ffdn` made from the UI would otherwise be ignored until audio
        // arrives — which looks exactly like "the FFDN button does nothing".
        let use_ffdn = self.params.ffdn.use_ffdn.value();
        let engine_target = if use_ffdn {
            ReverbEngine::Ffdn
        } else {
            ReverbEngine::CloudSeed
        };
        let engine_val = if use_ffdn { 1.0 } else { 0.0 };
        if engine_val != self.last_ffdn[0] {
            #[cfg(feature = "diag-log")]
            crate::diag::log(&format!(
                "ENGINE_SWITCH -> {:?} (param={})",
                engine_target, use_ffdn
            ));
            ctrl.set_engine(engine_target);
            self.last_ffdn[0] = engine_val;
        }

        #[cfg(feature = "diag-log")]
        if crate::diag::every(2000) {
            crate::diag::log(&format!(
                "PROC sr={} engine={:?} use_ffdn={} bypass={} freeze={} interp={} sleeping={}",
                self.sample_rate,
                ctrl.engine(),
                use_ffdn,
                self.params.global.bypass.value(),
                self.params.global.freeze.value(),
                self.params.switches.interpolation.value(),
                self.idle.sleeping
            ));
        }

        // ---- Texture chain order ----------------------------------------
        // The UI stores the layer processing order as a packed u64. We
        // only forward it to the DSP core when it actually changes, so
        // this costs a single atomic load per block in the steady state.
        {
            let packed = self.params.texture_order.load(Ordering::Relaxed);
            if packed != self.last_order_packed {
                let order = [
                    (packed & 0xFF) as usize,
                    ((packed >> 8) & 0xFF) as usize,
                    ((packed >> 16) & 0xFF) as usize,
                    ((packed >> 24) & 0xFF) as usize,
                    ((packed >> 32) & 0xFF) as usize,
                    ((packed >> 40) & 0xFF) as usize,
                ];
                ctrl.set_texture_order(order);
                self.last_order_packed = packed;
            }
        }

        let mut in_peak = 0.0f32;
        let mut non_finite = false;
        for ch in buffer.as_slice_immutable() {
            for s in ch.iter() {
                if !s.is_finite() {
                    non_finite = true;
                    continue;
                }
                let a = s.abs();
                if a > in_peak {
                    in_peak = a;
                }
            }
        }
        // Some hosts leave uninitialised or non-finite samples in the input
        // buffer. NaN/Inf would poison every delay line in the CloudSeed
        // feedback network and come out as a burst of white noise.
        if non_finite {
            #[cfg(feature = "diag-log")]
            crate::diag::log(&format!("NON_FINITE_INPUT peak={in_peak}"));
            for ch in buffer.as_slice() {
                for s in ch.iter_mut() {
                    if !s.is_finite() {
                        *s = 0.0;
                    }
                }
            }
        }

        if !self.idle.wake_check(in_peak) {
            for ch in buffer.as_slice() {
                ch.fill(0.0);
            }
            return ProcessStatus::Normal;
        }

        // ---- Wake-transition cache invalidation ----------------------
        if self.idle.did_wake() {
            self.last_pushed = [f64::NAN; PARAM_COUNT];
            self.last_tex = [f64::NAN; TEX_COUNT];
            self.last_illusion = [f64::NAN; 8];
            self.last_ffdn = [f64::NAN; 32];
        }

        // Master EQ switch
        let eq_off = !self.params.eq.enabled.value();

        for i in 0..PARAM_COUNT {
            let mut v = self.params.normalized(i);
            if eq_off && matches!(i, 44..=46) {
                v = 0.0;
            }
            if v != self.last_pushed[i] {
                ctrl.set_parameter(i, v);
                self.last_pushed[i] = v;
                self.idle.silent_samples = 0;
                self.idle.sleeping = false;
            }
        }
        ctrl.set_freeze(self.params.global.freeze.value());

        let cache = &mut self.last_tex;

        // ---- Shimmer ---------------------------------------------------
        let eff_shimmer_mix = if self.params.shimmer.enabled.value() {
            self.params.shimmer.mix.value()
        } else {
            0.0
        };
        push_tex(
            ctrl,
            cache,
            TextureParamId::ShimmerMix,
            eff_shimmer_mix as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ShimmerPitch,
            self.params.shimmer.pitch.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ShimmerFeedback,
            self.params.shimmer.feedback.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ShimmerLowCut,
            self.params.shimmer.low_cut.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ShimmerHighCut,
            self.params.shimmer.high_cut.value() as f64,
        );

        // ---- Mist ------------------------------------------------------
        let eff_mist_mix = if self.params.mist.enabled.value() {
            self.params.mist.mix.value()
        } else {
            0.0
        };
        push_tex(ctrl, cache, TextureParamId::MistMix, eff_mist_mix as f64);
        push_tex(
            ctrl,
            cache,
            TextureParamId::MistHP,
            self.params.mist.hp.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::MistFeedback,
            self.params.mist.feedback.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::MistDelay,
            self.params.mist.delay.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::MistRate,
            self.params.mist.rate.value() as f64,
        );

        // ---- Drift -----------------------------------------------------
        let eff_drift_mix = if self.params.drift.enabled.value() {
            self.params.drift.mix.value()
        } else {
            0.0
        };
        push_tex(ctrl, cache, TextureParamId::DriftMix, eff_drift_mix as f64);
        push_tex(
            ctrl,
            cache,
            TextureParamId::DriftFeedback,
            self.params.drift.feedback.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::DriftDelay,
            self.params.drift.delay.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::DriftRate,
            self.params.drift.rate.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::DriftDepth,
            self.params.drift.depth.value() as f64,
        );

        // ---- Crystal ---------------------------------------------------
        let eff_crystal_mix = if self.params.crystal.enabled.value() {
            self.params.crystal.mix.value()
        } else {
            0.0
        };
        push_tex(
            ctrl,
            cache,
            TextureParamId::CrystalMix,
            eff_crystal_mix as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::CrystalSize,
            self.params.crystal.size.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::CrystalDensity,
            self.params.crystal.density.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::CrystalFeedback,
            self.params.crystal.feedback.value() as f64,
        );

        // ---- Scatter ---------------------------------------------------
        let eff_scatter_mix = if self.params.scatter.enabled.value() {
            self.params.scatter.mix.value()
        } else {
            0.0
        };
        push_tex(
            ctrl,
            cache,
            TextureParamId::ScatterMix,
            eff_scatter_mix as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ScatterSpread,
            self.params.scatter.spread.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ScatterDensity,
            self.params.scatter.density.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ScatterSpeed,
            self.params.scatter.speed.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::ScatterFeedback,
            self.params.scatter.feedback.value() as f64,
        );

        // ---- Bloom -----------------------------------------------------
        let eff_bloom_mix = if self.params.bloom.enabled.value() {
            self.params.bloom.mix.value()
        } else {
            0.0
        };
        push_tex(ctrl, cache, TextureParamId::BloomMix, eff_bloom_mix as f64);
        push_tex(
            ctrl,
            cache,
            TextureParamId::BloomRise,
            self.params.bloom.rise.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::BloomSize,
            self.params.bloom.size.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::BloomFeedback,
            self.params.bloom.feedback.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::BloomTone,
            self.params.bloom.tone.value() as f64,
        );

        // ---- Velvet Noise ----------------------------------------------
        push_tex(
            ctrl,
            cache,
            TextureParamId::VelvetDiffusion,
            self.params.velvet.diffusion.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::VelvetDensity,
            self.params.velvet.density.value() as f64,
        );
        push_tex(
            ctrl,
            cache,
            TextureParamId::VelvetTone,
            self.params.velvet.tone.value() as f64,
        );

        // ---- ILLUSION — granular cloud with pitched overtones ---------------

        let illusion_spark = if self.params.illusion.enabled.value() {
            self.params.illusion.spark.value() as f64
        } else {
            0.0
        };

        // AURA is stored as a normalised 0..1 host parameter, but the
        // DSP wants semitones. Convert here so the cache stores the
        // physical value (and a normalised-value change that would
        // round to the same semitone does not spam the DSP).
        let aura_norm = self.params.illusion.aura.value() as f64;
        let aura_semis = ((aura_norm - 0.5) * 48.0).round();

        let illusion_vals: [f64; 8] = [
            illusion_spark,
            self.params.illusion.still.value() as f64,
            aura_semis,
            self.params.illusion.veil.value() as f64,
            self.params.illusion.wide.value() as f64,
            self.params.illusion.tint.value() as f64,
            self.params.illusion.rate.value() as f64,
            self.params.illusion.grain.value() as f64,
        ];

        for (i, &val) in illusion_vals.iter().enumerate() {
            if val != self.last_illusion[i] {
                match i {
                    0 => ctrl.set_illusion_spark(val),
                    1 => ctrl.set_illusion_still(val),
                    2 => ctrl.set_illusion_aura(val),
                    3 => ctrl.set_illusion_veil(val),
                    4 => ctrl.set_illusion_wide(val),
                    5 => ctrl.set_illusion_tint(val),
                    6 => ctrl.set_illusion_rate(val),
                    7 => ctrl.set_illusion_grain(val),
                    _ => {}
                }
                self.last_illusion[i] = val;
            }
        }

        // ---- Card master enables -----------------------------------------
        // When a card is off, we push neutral values for its parameters
        // so the DSP behaves as if the card didn't exist. The user's
        // stored values are preserved and restored the moment the
        // switch is turned back on (the change in effective value is
        // what triggers the cache to re-push).
        let space_on = self.params.ffdn.space_enabled.value();
        let network_on = self.params.ffdn.network_enabled.value();
        let character_on = self.params.ffdn.character_enabled.value();
        let shelves_on = self.params.ffdn.shelves_enabled.value();
        let modulation_on = self.params.ffdn.modulation_enabled.value();
        let filter_on = self.params.ffdn.filter_enabled.value();
        let dynamics_on = self.params.ffdn.dynamics_enabled.value();

        // ---- SPACE -------------------------------------------------------
        let size_ms = if space_on {
            5.0 + self.params.ffdn.size.value() as f64 * 195.0
        } else {
            50.0
        };
        if size_ms != self.last_ffdn[1] {
            ctrl.set_ffdn_size_ms(size_ms);
            self.last_ffdn[1] = size_ms;
        }

        let decay_sec = if space_on {
            0.1 + self.params.ffdn.decay.value() as f64 * 59.9
        } else {
            3.0
        };
        if decay_sec != self.last_ffdn[2] {
            ctrl.set_ffdn_decay_sec(decay_sec);
            self.last_ffdn[2] = decay_sec;
        }

        let spread = if space_on {
            self.params.ffdn.spread.value() as f64
        } else {
            0.5
        };
        if spread != self.last_ffdn[4] {
            ctrl.set_ffdn_spread(spread);
            self.last_ffdn[4] = spread;
        }

        let diffusion = if space_on {
            self.params.ffdn.diffusion.value() as f64
        } else {
            0.0
        };
        if diffusion != self.last_ffdn[12] {
            ctrl.set_ffdn_diffusion(diffusion);
            self.last_ffdn[12] = diffusion;
        }

        // ---- MODULATION (damping, modAmt, modRate) ----------------------
        let damping_hz = if modulation_on {
            500.0 + self.params.ffdn.damping.value() as f64 * 19500.0
        } else {
            8000.0
        };
        if damping_hz != self.last_ffdn[3] {
            ctrl.set_ffdn_damping_hz(damping_hz);
            self.last_ffdn[3] = damping_hz;
        }

        let mod_amount_ms = if modulation_on {
            self.params.ffdn.mod_amount.value() as f64 * 3.0
        } else {
            0.0
        };
        if mod_amount_ms != self.last_ffdn[5] {
            ctrl.set_ffdn_mod_amount_ms(mod_amount_ms);
            self.last_ffdn[5] = mod_amount_ms;
        }

        let mod_rate_hz = if modulation_on {
            0.1 + self.params.ffdn.mod_rate.value() as f64 * 4.9
        } else {
            0.7
        };
        if mod_rate_hz != self.last_ffdn[6] {
            ctrl.set_ffdn_mod_rate_hz(mod_rate_hz);
            self.last_ffdn[6] = mod_rate_hz;
        }

        // ---- NETWORK (matrix type) --------------------------------------
        let is_velvet = if network_on {
            self.params.ffdn.matrix_type.value() >= 0.5
        } else {
            false
        };
        let matrix_val = if is_velvet { 1.0 } else { 0.0 };
        if matrix_val != self.last_ffdn[7] {
            ctrl.set_ffdn_matrix_type(is_velvet);
            self.last_ffdn[7] = matrix_val;
        }

        // ---- SHELVES (frequency-dependent attenuation) ------------------
        let (bass_mult, treble_mult, bass_freq, treble_freq) = if shelves_on {
            (
                2.0_f64.powf((self.params.ffdn.bass_mult.value() as f64 - 0.5) * 2.0),
                2.0_f64.powf((self.params.ffdn.treble_mult.value() as f64 - 0.5) * 2.0),
                50.0 * 20.0_f64.powf(self.params.ffdn.bass_freq.value() as f64),
                1000.0 * 15.0_f64.powf(self.params.ffdn.treble_freq.value() as f64),
            )
        } else {
            (1.0, 1.0, 250.0, 4000.0)
        };

        let fda_changed = bass_mult != self.last_ffdn[8]
            || treble_mult != self.last_ffdn[9]
            || bass_freq != self.last_ffdn[10]
            || treble_freq != self.last_ffdn[11];

        if fda_changed {
            ctrl.set_ffdn_fda(bass_mult, treble_mult, bass_freq, treble_freq);
            self.last_ffdn[8] = bass_mult;
            self.last_ffdn[9] = treble_mult;
            self.last_ffdn[10] = bass_freq;
            self.last_ffdn[11] = treble_freq;
        }

        // ---- CHARACTER (cross, drive, tilt, ER) -------------------------
        let (cross, drive, tilt_freq_hz, tilt_amount, er_level, drive_on, tilt_on, er_on) =
            if character_on {
                (
                    self.params.ffdn.cross.value() as f64,
                    self.params.ffdn.drive.value() as f64,
                    100.0 * 100.0_f64.powf(self.params.ffdn.tilt_freq.value() as f64),
                    self.params.ffdn.tilt_amount.value() as f64,
                    self.params.ffdn.er_level.value() as f64,
                    self.params.ffdn.drive_enabled.value(),
                    self.params.ffdn.tilt_enabled.value(),
                    self.params.ffdn.er_enabled.value(),
                )
            } else {
                (0.0, 0.0, 1000.0, 0.5, 0.0, false, false, false)
            };

        if cross != self.last_ffdn[13] {
            ctrl.set_ffdn_cross_feed(cross);
            self.last_ffdn[13] = cross;
        }
        if drive != self.last_ffdn[14] {
            ctrl.set_ffdn_drive(drive);
            self.last_ffdn[14] = drive;
        }
        if tilt_freq_hz != self.last_ffdn[15] || tilt_amount != self.last_ffdn[16] {
            ctrl.set_ffdn_tilt(tilt_freq_hz, tilt_amount);
            self.last_ffdn[15] = tilt_freq_hz;
            self.last_ffdn[16] = tilt_amount;
        }
        if er_level != self.last_ffdn[17] {
            ctrl.set_ffdn_er_level(er_level);
            self.last_ffdn[17] = er_level;
        }

        let drive_val = if drive_on { 1.0 } else { 0.0 };
        if drive_val != self.last_ffdn[18] {
            ctrl.set_ffdn_drive_enabled(drive_on);
            self.last_ffdn[18] = drive_val;
        }
        let tilt_val = if tilt_on { 1.0 } else { 0.0 };
        if tilt_val != self.last_ffdn[19] {
            ctrl.set_ffdn_tilt_enabled(tilt_on);
            self.last_ffdn[19] = tilt_val;
        }
        let er_val = if er_on { 1.0 } else { 0.0 };
        if er_val != self.last_ffdn[20] {
            ctrl.set_ffdn_er_enabled(er_on);
            self.last_ffdn[20] = er_val;
        }

        // ---- NETWORK (lines, density, decorr) ---------------------------
        let lines = if network_on {
            (4.0 + (self.params.ffdn.lines.value() as f64 * 12.0).round()).clamp(4.0, 16.0)
        } else {
            8.0
        };
        if lines != self.last_ffdn[21] {
            ctrl.set_ffdn_lines(lines as usize);
            self.last_ffdn[21] = lines;
        }

        let density = if network_on {
            self.params.ffdn.density.value() as f64
        } else {
            0.5
        };
        if density != self.last_ffdn[22] {
            ctrl.set_ffdn_density(density);
            self.last_ffdn[22] = density;
        }

        let decorr = if network_on {
            self.params.ffdn.decorr.value() as f64
        } else {
            0.5
        };
        if decorr != self.last_ffdn[23] {
            ctrl.set_ffdn_decorr(decorr);
            self.last_ffdn[23] = decorr;
        }

        // ---- FILTER (LoopHP, LoopLP, MidFocus) --------------------------
        let loop_hp_hz = if filter_on {
            20.0 * (500.0_f64 / 20.0).powf(self.params.ffdn.loop_hp.value() as f64)
        } else {
            20.0
        };
        if loop_hp_hz != self.last_ffdn[24] {
            ctrl.set_ffdn_loop_hp(loop_hp_hz);
            self.last_ffdn[24] = loop_hp_hz;
        }

        let loop_lp_hz = if filter_on {
            2000.0 * (20000.0_f64 / 2000.0).powf(self.params.ffdn.loop_lp.value() as f64)
        } else {
            20000.0
        };
        if loop_lp_hz != self.last_ffdn[25] {
            ctrl.set_ffdn_loop_lp(loop_lp_hz);
            self.last_ffdn[25] = loop_lp_hz;
        }

        let mid_focus = if filter_on {
            self.params.ffdn.mid_focus.value() as f64
        } else {
            0.0
        };
        if mid_focus != self.last_ffdn[26] {
            ctrl.set_ffdn_mid_focus(mid_focus);
            self.last_ffdn[26] = mid_focus;
        }

        // ---- DYNAMICS (Attack, Ducking, Gate) ---------------------------
        let attack = if dynamics_on {
            self.params.ffdn.attack.value() as f64
        } else {
            0.0
        };
        if attack != self.last_ffdn[27] {
            ctrl.set_ffdn_attack(attack);
            self.last_ffdn[27] = attack;
        }

        let ducking = if dynamics_on {
            self.params.ffdn.ducking.value() as f64
        } else {
            0.0
        };
        if ducking != self.last_ffdn[28] {
            ctrl.set_ffdn_ducking(ducking);
            self.last_ffdn[28] = ducking;
        }

        let gate = if dynamics_on {
            self.params.ffdn.gate.value() as f64
        } else {
            0.0
        };
        if gate != self.last_ffdn[29] {
            ctrl.set_ffdn_gate(gate);
            self.last_ffdn[29] = gate;
        }

        // ---- TV-FDN Matrix Modulation ----
        let mat_mod = if modulation_on {
            self.params.ffdn.matrix_mod.value() as f64
        } else {
            0.0
        };
        let mat_rate = if modulation_on {
            0.01 + self.params.ffdn.matrix_rate.value() as f64 * 1.99
        } else {
            0.5 // Neutral rate
        };

        if mat_mod != self.last_ffdn[30] || mat_rate != self.last_ffdn[31] {
            ctrl.set_ffdn_matrix_modulation(mat_mod, mat_rate);
            self.last_ffdn[30] = mat_mod;
            self.last_ffdn[31] = mat_rate;
        }

        // ---- process in blocks -----------------------------------------
        let mut total_samples = 0usize;
        for (_offset, block) in buffer.iter_blocks(4096) {
            let mut channels = block.into_iter();
            match (channels.next(), channels.next()) {
                (Some(left), Some(right)) => {
                    total_samples = total_samples.saturating_add(left.len());
                    #[cfg(feature = "diag-log")]
                    {
                        let raw = left.len();
                        if raw > 4096 && crate::diag::every(100) {
                            crate::diag::log(&format!("BLOCK_OVERSIZE len={raw}"));
                        }
                    }
                    ctrl.process_block_inplace(left, right);
                }
                (Some(left), None) => {
                    total_samples = total_samples.saturating_add(left.len());
                    ctrl.process_mono_inplace(&mut left[..]);
                }
                _ => {}
            }
        }

        let mut out_peak = 0.0f32;
        for ch in buffer.as_slice_immutable() {
            for s in ch.iter() {
                let a = s.abs();
                if a > out_peak {
                    out_peak = a;
                }
            }
        }
        let hold = (IDLE_HOLD_S * self.sample_rate) as usize;
        if self
            .idle
            .sleep_check(in_peak, out_peak, total_samples, hold)
        {
            // Entering sleep for the first time this silent stretch.
            // Clear the DSP engine's internal buffers so that when
            // the plugin wakes up, it starts from a pristine state
            // rather than with a half-decayed tail that would
            // otherwise be mixed into the first samples of new audio.
            //
            // This is safe from a click standpoint: to reach this
            // branch, both input and output peaks must have been
            // below `SLEEP_LEVEL` (-100 dBFS) for `IDLE_HOLD_S`
            // seconds, which means the tail is already completely
            // inaudible. Zeroing it cannot produce an audible step.
            ctrl.clear_buffers();
        }

        ProcessStatus::Normal
    }
}

// ============================================================================
// Format impls
// ============================================================================

impl Vst3Plugin for PejvakRvbPlugin {
    const VST3_CLASS_ID: [u8; 16] = *b"PejvakDspRVB0001";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[
        Vst3SubCategory::Fx,
        Vst3SubCategory::Reverb,
        Vst3SubCategory::Spatial,
    ];
}

impl ClapPlugin for PejvakRvbPlugin {
    const CLAP_ID: &'static str = "com.pejvakdsp.pejvak-rvb";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("PEJVAK RVB – Hybrid Algorithmic Reverb");
    const CLAP_MANUAL_URL: Option<&'static str> = Some("https://github.com/Pejvak-DSP");
    const CLAP_SUPPORT_URL: Option<&'static str> = Some("https://github.com/Pejvak-DSP");
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::AudioEffect,
        ClapFeature::Reverb,
        ClapFeature::Stereo,
    ];
}

nice_export_vst3!(PejvakRvbPlugin);
nice_export_clap!(PejvakRvbPlugin);

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// The display → parse pair must round-trip for every sampled
    /// LineDecay value. Regression guard for the `ms`-suffix asymmetry:
    /// LineDecay is stored in seconds but displayed in milliseconds
    /// below one second.
    ///
    /// The comparison happens on the *normalised* 0..1 axis, where the
    /// error sources are uniform: the parse bisects through the
    /// 4001-entry value table (one step = 2.5e-4) and the display
    /// rounds to 0.5 ms / 0.01 s (worth up to ≈ 1.2e-3 normalised at
    /// the low end, where the curve is flat). A 3e-3 bound sits well
    /// above both — and far below the old bug, where "54 ms" parsed
    /// back as 54 *seconds* (an error of ≈ 0.99).
    #[test]
    fn line_decay_display_parse_round_trip() {
        let mut saw_ms_branch = false;
        let mut saw_s_branch = false;
        for i in 0..=100 {
            let n = i as f32 / 100.0;
            let s = display_parameter(16, n);
            let parsed = parse_parameter(16, &s).expect("displayed value must parse");
            assert!(
                (parsed - n).abs() < 3e-3,
                "LineDecay '{s}': normalized {} parsed back as {parsed}",
                n
            );
            if s.contains("ms") {
                saw_ms_branch = true;
            }
            if s.contains('s') && !s.contains("ms") {
                saw_s_branch = true;
            }
        }
        assert!(saw_ms_branch, "test never exercised the ms display branch");
        assert!(saw_s_branch, "test never exercised the s display branch");
    }

    /// Typing the displayed "800 ms" must give 0.8 seconds of decay —
    /// not saturate at the 60 s maximum (the pre-fix behaviour). The
    /// parse resolves through the value table, so the check is done at
    /// the physical level with one table step (≈ 2 ms here) of slack.
    #[test]
    fn typed_ms_value_is_interpreted_as_milliseconds() {
        let norm = parse_parameter(16, "800 ms").expect("parse");
        let seconds = scaled_parameter_value(16, norm as f64);
        assert!(
            (seconds - 0.8).abs() < 2e-3,
            "'800 ms' parsed as {seconds} s"
        );
    }

    /// Parameters that are genuinely stored in milliseconds (PreDelay)
    /// must keep interpreting "250 ms" as 250 — a global `ms` division
    /// would break them.
    #[test]
    fn millisecond_params_stay_in_milliseconds() {
        let norm = parse_parameter(1, "250 ms").expect("parse");
        let ms = scaled_parameter_value(1, norm as f64);
        assert!((ms - 250.0).abs() < 1e-6, "'250 ms' parsed as {ms} ms");
    }

    /// Unit handling: dB, %, -inf, and the on/off/pre/post keywords.
    #[test]
    fn parse_known_units_and_keywords() {
        // TapGain (index 8): "-6.0 dB" → linear gain 10^(-6/20).
        let gain = parse_parameter(8, "-6.0 dB").expect("parse");
        let linear = scaled_parameter_value(8, gain as f64);
        let expected = 10.0_f64.powf(-6.0 / 20.0);
        assert!((linear - expected).abs() < 1e-6);

        // WidthOut (index 41): "150 %" → 1.5.
        let width = parse_parameter(Parameter::WidthOut as usize, "150 %").expect("parse");
        let physical = scaled_parameter_value(Parameter::WidthOut as usize, width as f64);
        assert!((physical - 1.5).abs() < 1e-9);

        // "-inf" and the keywords.
        assert_eq!(parse_parameter(16, "-inf"), Some(0.0));
        assert_eq!(parse_parameter(4, "on"), Some(1.0));
        assert_eq!(parse_parameter(4, "off"), Some(0.0));
        assert_eq!(parse_parameter(47, "pre"), Some(0.0));
        assert_eq!(parse_parameter(47, "post"), Some(1.0));
    }

    /// Garbage input must be rejected, not coerced.
    #[test]
    fn parse_rejects_garbage() {
        assert_eq!(parse_parameter(16, "hello"), None);
        assert_eq!(parse_parameter(16, ""), None);
    }
}
