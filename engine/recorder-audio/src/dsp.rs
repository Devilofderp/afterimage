use std::f32::consts::PI;

const SAMPLE_RATE: f32 = 48_000.0;
const FFT_SIZE: usize = 256;
const HOP_SIZE: usize = FFT_SIZE / 2; // 128 samples = 2.67 ms at 48 kHz
const NUM_BINS: usize = FFT_SIZE / 2 + 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicDspSettings {
    pub noise_gate_enabled: bool,
    pub noise_gate_threshold_db: f32,
    pub noise_suppression_enabled: bool,
}

impl Default for MicDspSettings {
    fn default() -> Self {
        Self {
            noise_gate_enabled: false,
            noise_gate_threshold_db: -50.0,
            noise_suppression_enabled: false,
        }
    }
}

/// Second-order Butterworth high-pass biquad (80 Hz at 48 kHz) to remove desk rumble and DC hum.
struct BiquadHpf {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1_l: f32,
    z2_l: f32,
    z1_r: f32,
    z2_r: f32,
}

impl BiquadHpf {
    fn new(cutoff_hz: f32, sample_rate: f32) -> Self {
        let w0 = 2.0 * PI * (cutoff_hz / sample_rate);
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / std::f32::consts::SQRT_2; // Q = 0.7071 (Butterworth)
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    #[inline]
    fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let out_l = self.b0 * l + self.z1_l;
        self.z1_l = self.b1 * l - self.a1 * out_l + self.z2_l;
        self.z2_l = self.b2 * l - self.a2 * out_l;

        let out_r = self.b0 * r + self.z1_r;
        self.z1_r = self.b1 * r - self.a1 * out_r + self.z2_r;
        self.z2_r = self.b2 * r - self.a2 * out_r;

        (out_l, out_r)
    }
}

/// Smooth zero-latency noise gate with fast attack (2 ms), comfortable hold (120 ms),
/// and smooth exponential release (140 ms) plus 4 dB hysteresis to avoid chatter.
struct SmoothNoiseGate {
    open_threshold: f32,
    close_threshold: f32,
    env: f32,
    gain: f32,
    hold_counter: u32,
    hold_samples: u32,
    env_attack: f32,
    env_release: f32,
    gain_attack: f32,
    gain_release: f32,
    is_open: bool,
}

impl SmoothNoiseGate {
    fn new(threshold_db: f32) -> Self {
        let clamped_db = threshold_db.clamp(-80.0, -10.0);
        let open_threshold = 10.0f32.powf(clamped_db / 20.0);
        let close_threshold = 10.0f32.powf((clamped_db - 4.0) / 20.0);
        Self {
            open_threshold,
            close_threshold,
            env: 0.0,
            gain: 0.0,
            hold_counter: 0,
            hold_samples: (SAMPLE_RATE * 0.120) as u32, // 120 ms hold
            env_attack: (-1.0 / (SAMPLE_RATE * 0.0015)).exp(),
            env_release: (-1.0 / (SAMPLE_RATE * 0.035)).exp(),
            gain_attack: (-1.0 / (SAMPLE_RATE * 0.002)).exp(), // 2 ms attack
            gain_release: (-1.0 / (SAMPLE_RATE * 0.140)).exp(), // 140 ms release
            is_open: false,
        }
    }

    #[inline]
    fn process_stereo(&mut self, l: f32, r: f32) -> (f32, f32) {
        let level = l.abs().max(r.abs());
        if level > self.env {
            self.env = self.env_attack * self.env + (1.0 - self.env_attack) * level;
        } else {
            self.env = self.env_release * self.env + (1.0 - self.env_release) * level;
        }

        if self.env >= self.open_threshold {
            self.is_open = true;
            self.hold_counter = self.hold_samples;
        } else if self.is_open {
            if self.env >= self.close_threshold {
                self.hold_counter = self.hold_samples;
            } else if self.hold_counter > 0 {
                self.hold_counter -= 1;
            } else {
                self.is_open = false;
            }
        }

        let target = if self.is_open { 1.0 } else { 0.0 };
        if target > self.gain {
            self.gain = self.gain_attack * self.gain + (1.0 - self.gain_attack) * target;
        } else {
            self.gain = self.gain_release * self.gain + (1.0 - self.gain_release) * target;
            if self.gain < 1e-4 {
                self.gain = 0.0;
            }
        }

        (l * self.gain, r * self.gain)
    }
}

/// In-place radix-2 Cooley-Tukey complex FFT (power-of-two N = 256).
fn fft_inplace(re: &mut [f32], im: &mut [f32], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);

    // Bit-reversal permutation
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let sign = if inverse { 1.0f32 } else { -1.0f32 };
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let ang = sign * 2.0 * PI / (len as f32);
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
            }
            i += len;
        }
        len <<= 1;
    }

    if inverse {
        let inv_n = 1.0f32 / (n as f32);
        for i in 0..n {
            re[i] *= inv_n;
            im[i] *= inv_n;
        }
    }
}

/// Low-latency (256-sample = 5.33 ms, compensated in timestamp) overlap-add spectral Wiener
/// denoiser with adaptive noise-floor tracking and Ephraim-Malah decision-directed smoothing.
struct SpectralDenoiser {
    window: [f32; FFT_SIZE],
    in_buf_l: Vec<f32>,
    in_buf_r: Vec<f32>,
    prev_in_l: [f32; HOP_SIZE],
    prev_in_r: [f32; HOP_SIZE],
    ola_l: [f32; HOP_SIZE],
    ola_r: [f32; HOP_SIZE],
    out_q_l: Vec<f32>,
    out_q_r: Vec<f32>,
    noise_psd: [f32; NUM_BINS],
    prev_gain: [f32; NUM_BINS],
    prev_post_snr: [f32; NUM_BINS],
    frame_count: u64,
}

impl SpectralDenoiser {
    fn new() -> Self {
        let mut window = [0.0f32; FFT_SIZE];
        // Periodic sqrt-Hann analysis/synthesis window (COLA at 50% overlap -> exact unity sum).
        for (i, w) in window.iter_mut().enumerate() {
            let hann = 0.5 * (1.0 - (2.0 * PI * (i as f32) / (FFT_SIZE as f32)).cos());
            *w = hann.sqrt();
        }
        Self {
            window,
            in_buf_l: Vec::with_capacity(FFT_SIZE * 2),
            in_buf_r: Vec::with_capacity(FFT_SIZE * 2),
            prev_in_l: [0.0; HOP_SIZE],
            prev_in_r: [0.0; HOP_SIZE],
            ola_l: [0.0; HOP_SIZE],
            ola_r: [0.0; HOP_SIZE],
            out_q_l: Vec::with_capacity(FFT_SIZE * 2),
            out_q_r: Vec::with_capacity(FFT_SIZE * 2),
            noise_psd: [1e-7; NUM_BINS],
            prev_gain: [1.0; NUM_BINS],
            prev_post_snr: [1.0; NUM_BINS],
            frame_count: 0,
        }
    }

    fn process_block_in_place(&mut self, interleaved_stereo: &mut [f32]) {
        let num_frames = interleaved_stereo.len() / 2;
        if num_frames == 0 {
            return;
        }
        for i in 0..num_frames {
            self.in_buf_l.push(interleaved_stereo[i * 2]);
            self.in_buf_r.push(interleaved_stereo[i * 2 + 1]);
        }

        while self.in_buf_l.len() >= HOP_SIZE {
            let mut frame_l = [0.0f32; FFT_SIZE];
            let mut frame_r = [0.0f32; FFT_SIZE];
            frame_l[..HOP_SIZE].copy_from_slice(&self.prev_in_l);
            frame_r[..HOP_SIZE].copy_from_slice(&self.prev_in_r);
            frame_l[HOP_SIZE..].copy_from_slice(&self.in_buf_l[..HOP_SIZE]);
            frame_r[HOP_SIZE..].copy_from_slice(&self.in_buf_r[..HOP_SIZE]);
            self.prev_in_l.copy_from_slice(&self.in_buf_l[..HOP_SIZE]);
            self.prev_in_r.copy_from_slice(&self.in_buf_r[..HOP_SIZE]);
            self.in_buf_l.drain(..HOP_SIZE);
            self.in_buf_r.drain(..HOP_SIZE);

            self.process_stft_frame(&mut frame_l, &mut frame_r);
        }

        // Pull exact `num_frames` out (initial priming emits leading zeros matching exact latency).
        if self.out_q_l.len() < num_frames {
            let deficit = num_frames - self.out_q_l.len();
            for i in 0..deficit {
                interleaved_stereo[i * 2] = 0.0;
                interleaved_stereo[i * 2 + 1] = 0.0;
            }
            let avail = self.out_q_l.len();
            for i in 0..avail {
                interleaved_stereo[(deficit + i) * 2] = self.out_q_l[i];
                interleaved_stereo[(deficit + i) * 2 + 1] = self.out_q_r[i];
            }
            self.out_q_l.clear();
            self.out_q_r.clear();
        } else {
            for i in 0..num_frames {
                interleaved_stereo[i * 2] = self.out_q_l[i];
                interleaved_stereo[i * 2 + 1] = self.out_q_r[i];
            }
            self.out_q_l.drain(..num_frames);
            self.out_q_r.drain(..num_frames);
        }
    }

    fn process_stft_frame(&mut self, frame_l: &mut [f32; FFT_SIZE], frame_r: &mut [f32; FFT_SIZE]) {
        let mut re_l = [0.0f32; FFT_SIZE];
        let mut im_l = [0.0f32; FFT_SIZE];
        let mut re_r = [0.0f32; FFT_SIZE];
        let mut im_r = [0.0f32; FFT_SIZE];
        for i in 0..FFT_SIZE {
            re_l[i] = frame_l[i] * self.window[i];
            re_r[i] = frame_r[i] * self.window[i];
        }

        fft_inplace(&mut re_l, &mut im_l, false);
        fft_inplace(&mut re_r, &mut im_r, false);

        self.frame_count += 1;

        // Compute joint stereo power spectrum and speech-band activity ratio.
        let mut power = [0.0f32; NUM_BINS];
        let mut speech_energy = 0.0f32;
        let mut noise_ref_energy = 0.0f32;
        for k in 0..NUM_BINS {
            let pl = re_l[k] * re_l[k] + im_l[k] * im_l[k];
            let pr = re_r[k] * re_r[k] + im_r[k] * im_r[k];
            let p = 0.5 * (pl + pr);
            power[k] = p;
            // Speech formants: ~200 Hz .. 4000 Hz -> bins 1..22 at 48kHz/256 (187.5 Hz/bin)
            if (1..=22).contains(&k) {
                speech_energy += p;
                noise_ref_energy += self.noise_psd[k];
            }
        }

        let is_initial = self.frame_count <= 12;
        let is_noise_like = speech_energy < noise_ref_energy * 2.6;

        // Update noise floor estimate per bin.
        for k in 0..NUM_BINS {
            let p = power[k].max(1e-12);
            if is_initial {
                let n = self.frame_count as f32;
                self.noise_psd[k] = ((n - 1.0) * self.noise_psd[k] + p) / n;
            } else if p < self.noise_psd[k] {
                // Track downward swiftly when true noise floor drops.
                self.noise_psd[k] = 0.85 * self.noise_psd[k] + 0.15 * p;
            } else if is_noise_like {
                // During pauses, gently track steady ambient fan/AC hum upward.
                self.noise_psd[k] = 0.96 * self.noise_psd[k] + 0.04 * p;
            } else {
                // During active speech, barely allow noise estimate to creep upward.
                self.noise_psd[k] = 0.9985 * self.noise_psd[k] + 0.0015 * p.min(self.noise_psd[k] * 2.0);
            }
        }

        // Ephraim-Malah decision-directed Wiener gain with natural floor (-18 dB).
        const ALPHA_DD: f32 = 0.90;
        const OVER_SUB: f32 = 1.35;
        const MIN_GAIN: f32 = 0.12;
        let mut gains = [1.0f32; NUM_BINS];
        for k in 0..NUM_BINS {
            let n_psd = (self.noise_psd[k] * OVER_SUB).max(1e-12);
            let post_snr = (power[k] / n_psd).clamp(0.0, 1000.0);
            let prior_from_prev = self.prev_gain[k] * self.prev_gain[k] * self.prev_post_snr[k];
            let prior_snr =
                ALPHA_DD * prior_from_prev + (1.0 - ALPHA_DD) * (post_snr - 1.0).max(0.0);
            let wiener = (prior_snr / (1.0 + prior_snr)).clamp(MIN_GAIN, 1.0);
            gains[k] = wiener;
            self.prev_gain[k] = wiener;
            self.prev_post_snr[k] = post_snr;
        }

        // Mild frequency smoothing across adjacent bins to eliminate residual musical-noise tones.
        let mut smooth_gains = gains;
        for k in 1..(NUM_BINS - 1) {
            smooth_gains[k] = 0.2 * gains[k - 1] + 0.6 * gains[k] + 0.2 * gains[k + 1];
        }

        // Apply symmetric real gain to both positive and conjugate-symmetric negative bins.
        re_l[0] *= smooth_gains[0];
        im_l[0] *= smooth_gains[0];
        re_r[0] *= smooth_gains[0];
        im_r[0] *= smooth_gains[0];
        re_l[FFT_SIZE / 2] *= smooth_gains[FFT_SIZE / 2];
        im_l[FFT_SIZE / 2] *= smooth_gains[FFT_SIZE / 2];
        re_r[FFT_SIZE / 2] *= smooth_gains[FFT_SIZE / 2];
        im_r[FFT_SIZE / 2] *= smooth_gains[FFT_SIZE / 2];
        for k in 1..(FFT_SIZE / 2) {
            let g = smooth_gains[k];
            let mk = FFT_SIZE - k;
            re_l[k] *= g;
            im_l[k] *= g;
            re_l[mk] *= g;
            im_l[mk] *= g;
            re_r[k] *= g;
            im_r[k] *= g;
            re_r[mk] *= g;
            im_r[mk] *= g;
        }

        fft_inplace(&mut re_l, &mut im_l, true);
        fft_inplace(&mut re_r, &mut im_r, true);

        // Synthesis window + 50% overlap-add.
        for i in 0..HOP_SIZE {
            let out_l = self.ola_l[i] + re_l[i] * self.window[i];
            let out_r = self.ola_r[i] + re_r[i] * self.window[i];
            self.out_q_l.push(out_l);
            self.out_q_r.push(out_r);
            self.ola_l[i] = re_l[HOP_SIZE + i] * self.window[HOP_SIZE + i];
            self.ola_r[i] = re_r[HOP_SIZE + i] * self.window[HOP_SIZE + i];
        }
    }
}

/// Real-time microphone DSP chain: optional high-pass + compensated spectral noise suppression +
/// zero-latency smooth noise gate.
pub struct MicDspChain {
    settings: MicDspSettings,
    hpf: BiquadHpf,
    denoiser: Option<SpectralDenoiser>,
    gate: Option<SmoothNoiseGate>,
}

impl MicDspChain {
    pub fn new(settings: MicDspSettings) -> Self {
        let denoiser = if settings.noise_suppression_enabled {
            Some(SpectralDenoiser::new())
        } else {
            None
        };
        let gate = if settings.noise_gate_enabled {
            Some(SmoothNoiseGate::new(settings.noise_gate_threshold_db))
        } else {
            None
        };
        Self {
            settings,
            hpf: BiquadHpf::new(80.0, SAMPLE_RATE),
            denoiser,
            gate,
        }
    }

    pub fn is_active(&self) -> bool {
        self.settings.noise_gate_enabled || self.settings.noise_suppression_enabled
    }

    /// Algorithmic latency in audio frames (0 when only gate is on, 128 when STFT denoiser is on).
    /// Subtracted from mic capture timestamps so net A/V lag remains 0.0 ms.
    pub fn latency_samples(&self) -> i64 {
        if self.denoiser.is_some() {
            HOP_SIZE as i64
        } else {
            0
        }
    }

    pub fn process_in_place(&mut self, interleaved_stereo: &mut [f32]) {
        if !self.is_active() || interleaved_stereo.len() < 2 {
            return;
        }
        let num_frames = interleaved_stereo.len() / 2;

        // 1. 80 Hz high-pass rumble filter
        for i in 0..num_frames {
            let (l, r) = self
                .hpf
                .process_stereo(interleaved_stereo[i * 2], interleaved_stereo[i * 2 + 1]);
            interleaved_stereo[i * 2] = l;
            interleaved_stereo[i * 2 + 1] = r;
        }

        // 2. Spectral noise suppression (before noise gate so gate reacts to clean voice SNR)
        if let Some(denoiser) = self.denoiser.as_mut() {
            denoiser.process_block_in_place(interleaved_stereo);
        }

        // 3. Smooth zero-latency noise gate
        if let Some(gate) = self.gate.as_mut() {
            for i in 0..num_frames {
                let (l, r) =
                    gate.process_stereo(interleaved_stereo[i * 2], interleaved_stereo[i * 2 + 1]);
                interleaved_stereo[i * 2] = l;
                interleaved_stereo[i * 2 + 1] = r;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum / samples.len() as f64).sqrt() as f32
    }

    #[test]
    fn noise_gate_silences_below_threshold_and_passes_voice() {
        let mut chain = MicDspChain::new(MicDspSettings {
            noise_gate_enabled: true,
            noise_gate_threshold_db: -50.0,
            noise_suppression_enabled: false,
        });
        assert_eq!(chain.latency_samples(), 0);

        // -60 dB background hum (amp 0.001) should stay gated silent.
        let mut quiet = vec![0.0f32; 4800 * 2];
        for i in 0..4800 {
            let s = 0.001 * (2.0 * PI * 300.0 * i as f32 / SAMPLE_RATE).sin();
            quiet[i * 2] = s;
            quiet[i * 2 + 1] = s;
        }
        chain.process_in_place(&mut quiet);
        assert!(
            rms(&quiet[2400..]) < 0.0001,
            "Expected -60 dB noise to be gated below -50 dB threshold, got rms={}",
            rms(&quiet[2400..])
        );

        // -20 dB voice tone (amp 0.1) should open smoothly and pass near unity.
        let mut loud = vec![0.0f32; 4800 * 2];
        for i in 0..4800 {
            let s = 0.1 * (2.0 * PI * 440.0 * i as f32 / SAMPLE_RATE).sin();
            loud[i * 2] = s;
            loud[i * 2 + 1] = s;
        }
        chain.process_in_place(&mut loud);
        let out_rms = rms(&loud[1000..]);
        assert!(
            out_rms > 0.06,
            "Expected -20 dB voice signal to pass gate near unity, got rms={}",
            out_rms
        );
    }

    #[test]
    fn spectral_noise_suppression_attenuates_steady_noise_while_preserving_voice() {
        let mut chain = MicDspChain::new(MicDspSettings {
            noise_gate_enabled: false,
            noise_gate_threshold_db: -50.0,
            noise_suppression_enabled: true,
        });
        assert_eq!(chain.latency_samples(), HOP_SIZE as i64);

        // Deterministic PRNG white noise (amp ~0.015 = -36 dB)
        let mut seed = 0x1234_5678u32;
        let mut next_noise = || -> f32 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let f = ((seed >> 8) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0;
            f * 0.015
        };

        // Feed 0.4s of steady noise so noise estimator converges.
        let mut noise_only = vec![0.0f32; 19200 * 2];
        for i in 0..19200 {
            let n = next_noise();
            noise_only[i * 2] = n;
            noise_only[i * 2 + 1] = n;
        }
        let in_noise_rms = rms(&noise_only[19200..]);
        chain.process_in_place(&mut noise_only);
        let out_noise_rms = rms(&noise_only[19200..]);
        let attenuation_db = 20.0 * (in_noise_rms / out_noise_rms.max(1e-9)).log10();
        assert!(
            attenuation_db >= 12.0,
            "Expected >= 12 dB noise suppression, got {:.1} dB (in={}, out={})",
            attenuation_db,
            in_noise_rms,
            out_noise_rms
        );

        // Now feed speech-band tone (500 Hz + 1400 Hz, amp 0.2) + noise -> voice must stay loud and clear.
        let mut voice_plus_noise = vec![0.0f32; 9600 * 2];
        for i in 0..9600 {
            let t = i as f32 / SAMPLE_RATE;
            let voice = 0.15 * (2.0 * PI * 500.0 * t).sin() + 0.08 * (2.0 * PI * 1400.0 * t).sin();
            let s = voice + next_noise();
            voice_plus_noise[i * 2] = s;
            voice_plus_noise[i * 2 + 1] = s;
        }
        let in_voice_rms = rms(&voice_plus_noise[4800..]);
        chain.process_in_place(&mut voice_plus_noise);
        let out_voice_rms = rms(&voice_plus_noise[4800..]);
        assert!(
            out_voice_rms > in_voice_rms * 0.78,
            "Voice signal degraded too much: in_rms={:.4}, out_rms={:.4}",
            in_voice_rms,
            out_voice_rms
        );
    }
}
