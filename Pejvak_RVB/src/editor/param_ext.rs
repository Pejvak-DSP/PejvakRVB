//! A `ParamSetter` wrapper that updates the plugin's own parameter values
//! *immediately* instead of waiting for the host to echo them back.
//!
//! `nice-plug` intentionally does not touch a parameter's local value while
//! the host is processing audio. It sends `performEdit()` (VST3) or queues an
//! output event (CLAP) and assumes the host will deliver the new value on the
//! next `process()` callback. That assumption does not hold everywhere:
//!
//!   * FL Studio's CLAP host does not flush plugin-originated parameter
//!     events while the transport is stopped, even though it keeps calling
//!     `process()` with silence.
//!   * Cubase can defer the echo until its next automation pass.
//!   * REAPER stops calling `process()` when the plugin is bypassed (the
//!     upstream `nice-plug` source calls this out explicitly).
//!
//! The visible symptom is that header toggles, the engine switch, and even
//! preset loads appear to do nothing: the parameter read back by the UI and
//! by the DSP stays at the old value until audio starts.
//!
//! The fix is to write the value into nice-plug's atomic parameter storage
//! ourselves before notifying the host. The storage is lock-free and the
//! audio thread only reads it at block boundaries, so this is safe. The
//! normal `begin_set_parameter` / `set_parameter` / `end_set_parameter`
//! sequence is preserved so the host still receives the edit for automation
//! recording and its own generic editor.

use nice_plug::prelude::{Param, ParamSetter as InnerParamSetter};

/// Rejects non-finite normalized values and clamps finite ones to `[0, 1]`.
/// `f32::clamp` alone propagates NaN, and a NaN parameter would poison every
/// delay line on the audio thread.
#[inline]
fn sanitize_normalized(normalized: f32) -> Option<f32> {
    if normalized.is_finite() {
        Some(normalized.clamp(0.0, 1.0))
    } else {
        None
    }
}

/// Snaps a normalized value to the parameter's step grid, matching what
/// nice-plug's local parameter storage does internally. `FloatParam` reports
/// `step_count() == None` even when a step size is configured, so the value is
/// always round-tripped through `preview_plain` / `preview_normalized`. For a
/// continuous 0..1 parameter this is the identity.
#[inline]
fn canonical_normalized<P: Param>(param: &P, normalized: f32) -> f32 {
    param.preview_normalized(param.preview_plain(normalized))
}

/// Thin wrapper around [`nice_plug::prelude::ParamSetter`] with the same API,
/// but every value change is applied locally first.
pub struct ParamSetter<'a> {
    inner: InnerParamSetter<'a>,
}

impl<'a> ParamSetter<'a> {
    #[inline]
    pub fn new(inner: InnerParamSetter<'a>) -> Self {
        Self { inner }
    }

    #[inline]
    pub fn begin_set_parameter<P: Param>(&self, param: &P) {
        self.inner.begin_set_parameter(param);
    }

    /// Applies a normalized `[0, 1]` value to the parameter's local storage
    /// before forwarding the edit to the host.
    #[inline]
    pub fn set_parameter_normalized<P: Param>(&self, param: &P, normalized: f32) {
        let Some(normalized) = sanitize_normalized(normalized) else {
            return;
        };
        let normalized = canonical_normalized(param, normalized);
        // SAFETY: parameter values are backed by lock-free atomics. This runs
        // on the plugin GUI thread and mirrors what nice-plug's own wrappers
        // do through `InternalParamMut::_internal_set_normalized_value`
        // (VST3 `set_normalized_value_by_hash`, CLAP parameter updates). The
        // write is an atomic store of a finite, clamped, step-snapped value;
        // the audio thread only reads these atomics at block boundaries.
        // nice-plug exposes no safe setter for the local storage, and its
        // host-echo path is not reliable in FL Studio (stopped transport),
        // Cubase (deferred echo) and REAPER (bypassed plugin), so the value
        // is applied locally before notifying the host.
        unsafe {
            param
                .as_ptr()
                ._internal_set_normalized_value(normalized);
        }
        self.inner.set_parameter_normalized(param, normalized);
    }

    /// Sets a plain (un-normalized) value locally and forwards it to the host.
    #[inline]
    pub fn set_parameter<P: Param>(&self, param: &P, value: P::Plain) {
        // Go through the normalized path so discrete parameters snap to their
        // steps exactly like they would once the host echoes the edit back.
        self.set_parameter_normalized(param, param.preview_normalized(value));
    }

    #[inline]
    pub fn end_set_parameter<P: Param>(&self, param: &P) {
        self.inner.end_set_parameter(param);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nice_plug::prelude::{BoolParam, FloatParam, FloatRange};

    #[test]
    fn sanitize_normalized_rejects_non_finite() {
        assert_eq!(sanitize_normalized(f32::NAN), None);
        assert_eq!(sanitize_normalized(f32::INFINITY), None);
        assert_eq!(sanitize_normalized(f32::NEG_INFINITY), None);
        assert_eq!(
            sanitize_normalized(-0.5).map(f32::to_bits),
            Some(0.0_f32.to_bits())
        );
        assert_eq!(
            sanitize_normalized(1.5).map(f32::to_bits),
            Some(1.0_f32.to_bits())
        );
        assert_eq!(
            sanitize_normalized(0.25).map(f32::to_bits),
            Some(0.25_f32.to_bits())
        );
    }

    #[test]
    fn canonical_normalized_snaps_stepped_float() {
        let param = FloatParam::new("Step", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
            .with_step_size(1.0 / 12.0);
        let snapped = canonical_normalized(&param, 0.52);
        let step = 1.0 / 12.0;
        assert!(
            (snapped / step - (snapped / step).round()).abs() < 1e-4,
            "value {snapped} is not on the step grid"
        );
        assert!(
            (snapped - 0.5).abs() < 1e-4,
            "unexpected snapped value: {snapped}"
        );
    }

    #[test]
    fn canonical_normalized_keeps_continuous_values() {
        let param = FloatParam::new("Cont", 0.0, FloatRange::Linear { min: 0.0, max: 1.0 });
        assert!((canonical_normalized(&param, 0.37) - 0.37).abs() < 1e-6);
    }

    #[test]
    fn canonical_normalized_binarizes_bool() {
        let param = BoolParam::new("Switch", false);
        assert_eq!(
            canonical_normalized(&param, 0.4).to_bits(),
            0.0_f32.to_bits()
        );
        assert_eq!(
            canonical_normalized(&param, 0.6).to_bits(),
            1.0_f32.to_bits()
        );
    }
}
