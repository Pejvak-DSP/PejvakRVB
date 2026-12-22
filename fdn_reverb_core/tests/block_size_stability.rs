//! Regression tests for host-specific buffer handling.
//!
//! FL Studio is known to call `process()` with wildly different block
//! sizes during live playback (~128 samples) and offline rendering
//! (1024..4096 samples), and it keeps calling the plugin even while the
//! transport is stopped. Any block-size dependence in the DSP state
//! therefore shows up as "live playback sounds wrong, render sounds
//! correct".
//!
//! CloudSeed is a per-sample algorithm, so partitioning the same input
//! into different block sizes must produce the same output. These tests
//! make that contract explicit.
//!
//! The CloudSeed modulators draw their starting LFO phase from a global
//! instance counter (`LFO_INSTANCE_COUNTER`). Two controllers created in a
//! row therefore start with different phases, which is desirable for
//! decorrelation in production but makes cross-instance comparisons
//! meaningless. Every test that constructs a controller takes `TEST_LOCK`
//! and resets the counter first so the comparison is actually about block
//! sizes and not about the random starting phase.

use std::sync::atomic::Ordering;
use std::sync::Mutex;

use fdn_reverb_core::cloudseed::modulated_allpass::LFO_INSTANCE_COUNTER;
use fdn_reverb_core::cloudseed::params::DEFAULT_PARAMS;
use fdn_reverb_core::cloudseed::{ReverbController, BUFFER_SIZE};

/// Serialises controller construction so the global LFO counter reset in
/// `new_deterministic_controller` is not disturbed by another test thread.
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Builds a controller whose modulator phases do not depend on how many
/// controllers were created before it.
fn new_deterministic_controller(samplerate: i32) -> ReverbController {
    LFO_INSTANCE_COUNTER.store(0, Ordering::Relaxed);
    let mut ctrl = ReverbController::new(samplerate);
    for (i, &v) in DEFAULT_PARAMS.iter().enumerate() {
        ctrl.set_parameter(i, v);
    }
    ctrl
}

/// Deterministic pseudo-random input in [-0.5, 0.5] (xorshift32).
fn test_signal(len: usize) -> Vec<f32> {
    let mut s = 0x1234_5678u32;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        out.push((s as f32 / u32::MAX as f32) - 0.5);
    }
    out
}

fn render(block_size: usize, input: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let mut ctrl = new_deterministic_controller(44_100);

    let mut l = input.to_vec();
    let mut r: Vec<f32> = input.iter().map(|s| *s * 0.75).collect();

    let mut pos = 0;
    while pos < input.len() {
        let n = block_size.min(input.len() - pos).min(BUFFER_SIZE);
        ctrl.process_block_inplace(&mut l[pos..pos + n], &mut r[pos..pos + n]);
        pos += n;
    }
    (l, r)
}

fn rms(x: &[f32]) -> f64 {
    let sum: f64 = x.iter().map(|s| (*s as f64) * (*s as f64)).sum();
    (sum / x.len() as f64).sqrt()
}

/// A host may change the block size from one callback to the next. That
/// used to make the delay-line feedback read stale samples left over from an
/// older, differently sized block. Verify that switching sizes mid-stream
/// stays finite and bounded.
#[test]
fn varying_block_sizes_stay_finite() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ctrl = new_deterministic_controller(44_100);

    let input = test_signal(20_000);
    let (ref_l, ref_r) = render(4096, &input);
    let mut pos = 0usize;
    let sizes = [4096usize, 1, 128, 3, 1024, 64, 4096, 7, 256, 512];
    let mut k = 0usize;
    let mut peak = 0.0f32;

    while pos < input.len() {
        let n = sizes[k % sizes.len()].min(input.len() - pos);
        let mut l = input[pos..pos + n].to_vec();
        let mut r: Vec<f32> = input[pos..pos + n].iter().map(|s| *s * 0.75).collect();
        ctrl.process_block_inplace(&mut l, &mut r);
        for s in l.iter().chain(r.iter()) {
            assert!(s.is_finite(), "non-finite output at pos {pos}, n {n}");
            peak = peak.max(s.abs());
        }
        // Compare against the fixed-block render at the same absolute samples.
        let max_diff = l
            .iter()
            .zip(ref_l[pos..pos + n].iter())
            .chain(r.iter().zip(ref_r[pos..pos + n].iter()))
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_diff < 1.0e-4,
            "variable blocks changed the output at pos {pos}, n {n}: diff={max_diff}"
        );
        pos += n;
        k += 1;
    }

    assert!(peak < 50.0, "variable block sizes produced an unstable peak {peak}");
}

/// Every block size must stay finite and bounded. This is the safety net
/// that matters in a host: a partition must never blow up the feedback
/// network or emit NaN/Inf.
#[test]
fn all_block_sizes_stay_finite_and_bounded() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let input = test_signal(44_100 / 2);

    let (l_ref, r_ref) = render(4096, &input);
    let ref_peak = l_ref
        .iter()
        .chain(r_ref.iter())
        .map(|s| s.abs())
        .fold(0.0f32, f32::max);

    for block in [1usize, 2, 3, 7, 16, 64, 128, 333, 512, 1024] {
        let (l, r) = render(block, &input);

        assert!(
            l.iter().chain(r.iter()).all(|s| s.is_finite()),
            "non-finite output at block size {block}"
        );

        // The delay-line feedback ring makes the tail partition-independent,
        // but still bound the peak here as a safety net against instability.
        let peak = l
            .iter()
            .chain(r.iter())
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        assert!(
            peak < ref_peak * 4.0 + 1.0,
            "block size {block} produced an unstable peak ({peak} vs ref {ref_peak})"
        );
    }
}

/// The original CloudSeed fed `filterOutputBuffer[i]` back at the block-local
/// index `i`, tying the feedback period to the host's block size. FL Studio's
/// variable buffers then produced static/white noise (CloudSeed issue #12).
/// The Rust port uses a circular feedback buffer with a running cursor, so
/// the same audio stream must now render identically at every block size.
#[test]
fn output_is_independent_of_block_size() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let input = test_signal(44_100 / 2);

    let (l_ref, r_ref) = render(4096, &input);

    for block in [1usize, 2, 3, 7, 16, 64, 128, 333, 512, 1024] {
        let (l, r) = render(block, &input);
        let max_diff_l = l
            .iter()
            .zip(l_ref.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        let max_diff_r = r
            .iter()
            .zip(r_ref.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);

        assert!(
            max_diff_l < 1.0e-4 && max_diff_r < 1.0e-4,
            "block size {block} changed the output: L={max_diff_l} R={max_diff_r}"
        );
    }
}

#[test]
fn silence_does_not_generate_noise() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for block in [1usize, 128, 4096] {
        let mut ctrl = new_deterministic_controller(44_100);
        let mut l = vec![0.0f32; block];
        let mut r = vec![0.0f32; block];

        let mut peak = 0.0f32;
        for _ in 0..(44_100 / block.max(1)).clamp(1, 400) {
            ctrl.process_block_inplace(&mut l, &mut r);
            for s in l.iter().chain(r.iter()) {
                assert!(s.is_finite(), "non-finite silence output at block {block}");
                peak = peak.max(s.abs());
            }
        }
        assert!(peak < 1.0e-6, "silence produced noise: peak={peak} block={block}");
    }
}

#[test]
fn stopped_transport_silence_is_bit_clean() {
    // FL keeps calling `process()` with zeroed buffers while the transport
    // is stopped. This must not accumulate energy.
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ctrl = new_deterministic_controller(44_100);

    let mut l = vec![0.0f32; 128];
    let mut r = vec![0.0f32; 128];
    let mut energy = 0.0f64;
    for _ in 0..1000 {
        ctrl.process_block_inplace(&mut l, &mut r);
        energy += rms(&l) + rms(&r);
    }
    assert!(energy < 1.0e-3, "zero input accumulated energy: {energy}");
}

/// A block larger than the controller's fixed internal `BUFFER_SIZE` must not
/// leak unprocessed scratch samples. The plugin wrapper chunks host buffers at
/// 4096 samples, but direct controller callers must still get silence in the
/// unprocessed tail instead of stale memory.
#[test]
fn oversize_block_tail_is_zeroed() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ctrl = new_deterministic_controller(44_100);

    let oversize = BUFFER_SIZE + 512;
    let mut l = vec![0.25f32; oversize];
    let mut r = vec![-0.25f32; oversize];
    ctrl.process_block_inplace(&mut l, &mut r);

    assert!(
        l[BUFFER_SIZE..].iter().all(|&s| s == 0.0),
        "left channel tail past BUFFER_SIZE was not zeroed"
    );
    assert!(
        r[BUFFER_SIZE..].iter().all(|&s| s == 0.0),
        "right channel tail past BUFFER_SIZE was not zeroed"
    );
    assert!(
        l[..BUFFER_SIZE]
            .iter()
            .chain(r[..BUFFER_SIZE].iter())
            .all(|s| s.is_finite()),
        "processed oversize block produced non-finite samples"
    );
}

#[test]
fn impulses_and_silence_gaps_stay_finite() {
    // Simulates FL live playback: a note, silence, another note, with the
    // block boundaries falling mid-signal.
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut ctrl = new_deterministic_controller(48_000);

    let mut l = vec![0.0f32; 257];
    let mut r = vec![0.0f32; 257];

    for burst in 0..8 {
        for i in 0..l.len() {
            let phase = (burst * l.len() + i) as f32 * 0.05;
            let v = if i < 32 { phase.sin() * 0.8 } else { 0.0 };
            l[i] = v;
            r[i] = -v;
        }
        ctrl.process_block_inplace(&mut l, &mut r);
        assert!(
            l.iter().chain(r.iter()).all(|s| s.is_finite()),
            "non-finite output in burst {burst}"
        );
        assert!(
            l.iter().chain(r.iter()).all(|s| s.abs() < 100.0),
            "output blew up in burst {burst}"
        );
    }
}
