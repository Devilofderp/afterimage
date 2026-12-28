use parking_lot::Mutex;

/// Ring buffer capacity in stereo frames (4 seconds at 48 kHz = 192,000 frames = ~1.5 MB).
const RING_CAPACITY_FRAMES: usize = 48_000 * 4;
/// Symmetric snap tolerance (15 ms at 48 kHz) so multi-packet bursts never push audio late.
const SNAP_THRESHOLD_FRAMES: i64 = 720;
/// Tight gentle clock-drift correction threshold (3 ms at 48 kHz) so steady-state sync stays < 3 ms.
const DRIFT_NUDGE_THRESHOLD_FRAMES: i64 = 144;

struct Inner {
    /// Interleaved stereo ring storage (`RING_CAPACITY_FRAMES * 2` floats).
    samples: Vec<f32>,
    /// Absolute sample index corresponding to each frame slot, so stale data is read as silence (0.0).
    slot_indices: Vec<i64>,
    /// Next expected sample index to write to for seamless jitter absorption.
    next_write_sample: i64,
    initialized: bool,
    sustained_drift_packets: i32,
    silence_gaps_filled: u64,
    drift_corrections: u64,
}

/// QPC-anchored stereo PCM buffer for one audio source stream.
/// Automatically fills silent gaps with zeros and applies inaudible 1-sample drift compensation
/// so long multi-hour sessions stay tightly synchronized with the master QPC clock.
pub struct TimedPcmBuffer {
    inner: Mutex<Inner>,
}

impl TimedPcmBuffer {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                samples: vec![0.0; RING_CAPACITY_FRAMES * 2],
                slot_indices: vec![i64::MIN; RING_CAPACITY_FRAMES],
                next_write_sample: 0,
                initialized: false,
                sustained_drift_packets: 0,
                silence_gaps_filled: 0,
                drift_corrections: 0,
            }),
        }
    }

    /// Pushes interleaved stereo `f32` samples whose end corresponds to `expected_end_sample` on the QPC master clock.
    pub fn push_interleaved(&self, interleaved_stereo: &[f32], expected_end_sample: i64) {
        let num_frames = interleaved_stereo.len() / 2;
        if num_frames == 0 {
            return;
        }
        self.push_interleaved_at_start(interleaved_stereo, expected_end_sample - num_frames as i64);
    }

    /// Pushes interleaved stereo `f32` samples whose first sample corresponds to `expected_start_sample`
    /// on the QPC master clock (directly anchored to WASAPI `pu64QPCPosition`).
    pub fn push_interleaved_at_start(
        &self,
        interleaved_stereo: &[f32],
        expected_start_sample: i64,
    ) {
        let num_frames = interleaved_stereo.len() / 2;
        if num_frames == 0 {
            return;
        }
        let expected_start = expected_start_sample;
        let mut st = self.inner.lock();

        if !st.initialized {
            st.next_write_sample = expected_start.max(0);
            st.initialized = true;
        } else {
            let drift = expected_start - st.next_write_sample;
            if drift > SNAP_THRESHOLD_FRAMES {
                // Real silence gap (e.g., loopback idle or device reconnect): jump forward, leaving zeros in gap.
                st.next_write_sample = expected_start;
                st.sustained_drift_packets = 0;
                st.silence_gaps_filled += 1;
            } else if drift < -SNAP_THRESHOLD_FRAMES {
                // Multi-packet burst or clock jump backward: snap immediately instead of pushing audio late.
                st.next_write_sample = expected_start.max(0);
                st.sustained_drift_packets = 0;
                st.drift_corrections += 1;
            } else if drift > DRIFT_NUDGE_THRESHOLD_FRAMES {
                st.sustained_drift_packets = st.sustained_drift_packets.saturating_add(1);
                if st.sustained_drift_packets >= 3 {
                    let step = if drift > DRIFT_NUDGE_THRESHOLD_FRAMES * 2 { 2 } else { 1 };
                    st.next_write_sample += step;
                    st.sustained_drift_packets = 0;
                    st.drift_corrections += 1;
                }
            } else if drift < -DRIFT_NUDGE_THRESHOLD_FRAMES {
                st.sustained_drift_packets = st.sustained_drift_packets.saturating_sub(1);
                if st.sustained_drift_packets <= -3 {
                    let step = if drift < -(DRIFT_NUDGE_THRESHOLD_FRAMES * 2) { 2 } else { 1 };
                    st.next_write_sample = (st.next_write_sample - step).max(0);
                    st.sustained_drift_packets = 0;
                    st.drift_corrections += 1;
                }
            } else {
                st.sustained_drift_packets = 0;
            }
        }

        let start = st.next_write_sample;
        for i in 0..num_frames {
            let abs_idx = start + i as i64;
            if abs_idx < 0 {
                continue;
            }
            let slot = (abs_idx as usize) % RING_CAPACITY_FRAMES;
            st.samples[slot * 2] = interleaved_stereo[i * 2];
            st.samples[slot * 2 + 1] = interleaved_stereo[i * 2 + 1];
            st.slot_indices[slot] = abs_idx;
        }
        st.next_write_sample = start + num_frames as i64;
    }

    /// Directly writes interleaved stereo samples at an exact sample offset (useful for deterministic sync tests).
    pub fn push_at_exact_sample(&self, start_sample: i64, interleaved_stereo: &[f32]) {
        let num_frames = interleaved_stereo.len() / 2;
        if num_frames == 0 {
            return;
        }
        let mut st = self.inner.lock();
        for i in 0..num_frames {
            let abs_idx = start_sample + i as i64;
            if abs_idx < 0 {
                continue;
            }
            let slot = (abs_idx as usize) % RING_CAPACITY_FRAMES;
            st.samples[slot * 2] = interleaved_stereo[i * 2];
            st.samples[slot * 2 + 1] = interleaved_stereo[i * 2 + 1];
            st.slot_indices[slot] = abs_idx;
        }
        st.next_write_sample = start_sample + num_frames as i64;
        st.initialized = true;
    }

    /// Sums samples for `[start_sample .. start_sample + num_frames)` into `dst_interleaved`.
    /// Any sample not written (silence gap or inactive source) contributes exact `0.0`.
    pub fn sum_into(&self, start_sample: i64, dst_interleaved: &mut [f32]) {
        let num_frames = dst_interleaved.len() / 2;
        let st = self.inner.lock();
        for i in 0..num_frames {
            let abs_idx = start_sample + i as i64;
            if abs_idx < 0 {
                continue;
            }
            let slot = (abs_idx as usize) % RING_CAPACITY_FRAMES;
            if st.slot_indices[slot] == abs_idx {
                dst_interleaved[i * 2] += st.samples[slot * 2];
                dst_interleaved[i * 2 + 1] += st.samples[slot * 2 + 1];
            }
        }
    }

    pub fn stats(&self) -> (u64, u64) {
        let st = self.inner.lock();
        (st.silence_gaps_filled, st.drift_corrections)
    }
}

impl Default for TimedPcmBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_silence_gaps_with_zeros() {
        let buf = TimedPcmBuffer::new();
        // Write 480 frames of 0.5 starting at sample 0
        let a = vec![0.5f32; 480 * 2];
        buf.push_interleaved(&a, 480);

        // Leave a 4800-frame (100 ms) silence gap, then write 480 frames of -0.25 at [5280..5760)
        let b = vec![-0.25f32; 480 * 2];
        buf.push_interleaved(&b, 5760);

        let (gaps, _) = buf.stats();
        assert_eq!(gaps, 1);

        let mut out = vec![0.0f32; 6000 * 2];
        buf.sum_into(0, &mut out);

        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[479 * 2] - 0.5).abs() < 1e-6);
        // Gap must be exact 0.0
        assert_eq!(out[1000 * 2], 0.0);
        assert_eq!(out[5000 * 2], 0.0);
        // Second burst must be exact -0.25
        assert!((out[5280 * 2] + 0.25).abs() < 1e-6);
        assert!((out[5759 * 2] + 0.25).abs() < 1e-6);
    }

    #[test]
    fn compensates_sustained_clock_drift() {
        let buf = TimedPcmBuffer::new();
        let pkt = vec![0.25f32; 480 * 2];
        // Start at 0, then simulate a 15ms ahead clock over 12 packets.
        buf.push_interleaved(&pkt, 480);
        for i in 1..=12 {
            let nominal_end = (i + 1) * 480;
            buf.push_interleaved(&pkt, nominal_end + 700);
        }
        let (_, corrections) = buf.stats();
        assert!(corrections >= 1, "expected drift correction to trigger");
    }
}
