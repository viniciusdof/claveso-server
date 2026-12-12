use claveso_protocol::limits::WAVEFORM_PEAKS;

pub const REFERENCE_LUFS: f64 = -18.0;
/// `ebur128` reports this floor for silence, where a gain would be absurd.
const SILENCE_LUFS: f64 = -70.0;
/// 10 ms at the 8 kHz the waveform is decoded at.
const SAMPLES_PER_BUCKET: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loudness {
    /// `None` for silence.
    pub integrated_lufs: Option<f64>,
    /// Linear, 1.0 is full scale.
    pub true_peak: f64,
}

impl Loudness {
    #[must_use]
    pub fn energy(self) -> f64 {
        self.integrated_lufs
            .map_or(0.0, |lufs| 10_f64.powf(lufs / 10.0))
    }
}

#[must_use]
pub fn parse_summary(log: &str) -> Option<Loudness> {
    let summary = &log[log.rfind("Summary:")?..];
    let mut integrated = None;
    let mut peak = None;
    for line in summary.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("I:") {
            integrated = number(rest, "LUFS");
        } else if let Some(rest) = line.strip_prefix("Peak:") {
            peak = number(rest, "dBFS");
        }
    }
    let (integrated, peak) = (integrated?, peak?);
    if integrated.is_nan() || peak.is_nan() {
        return None;
    }
    Some(Loudness {
        integrated_lufs: (integrated > SILENCE_LUFS).then_some(integrated),
        true_peak: 10_f64.powf(peak / 20.0),
    })
}

fn number(text: &str, unit: &str) -> Option<f64> {
    text.trim().strip_suffix(unit)?.trim().parse().ok()
}

#[must_use]
pub fn gain_db(lufs: f64) -> f64 {
    round_db(REFERENCE_LUFS - lufs)
}

/// Rounded to 0.01 dB, the precision `ReplayGain` tags use.
#[must_use]
pub fn round_db(db: f64) -> f64 {
    (db * 100.0).round() / 100.0
}

#[must_use]
pub fn gain_from_energy(energy: f64) -> Option<f64> {
    (energy > 0.0).then(|| gain_db(10.0 * energy.log10()))
}

/// Folds signed 16-bit little-endian mono samples into a fixed number of peaks.
#[derive(Debug, Default)]
pub struct Peaks {
    buckets: Vec<u16>,
    current: u16,
    filled: usize,
    odd_byte: Option<u8>,
}

impl Peaks {
    pub fn push(&mut self, mut bytes: &[u8]) {
        if let Some(low) = self.odd_byte.take() {
            let Some((&high, rest)) = bytes.split_first() else {
                self.odd_byte = Some(low);
                return;
            };
            self.sample(i16::from_le_bytes([low, high]));
            bytes = rest;
        }
        let (pairs, odd) = bytes.as_chunks::<2>();
        for &pair in pairs {
            self.sample(i16::from_le_bytes(pair));
        }
        self.odd_byte = odd.first().copied();
    }

    fn sample(&mut self, sample: i16) {
        self.current = self.current.max(sample.unsigned_abs());
        self.filled += 1;
        if self.filled == SAMPLES_PER_BUCKET {
            self.buckets.push(self.current);
            self.current = 0;
            self.filled = 0;
        }
    }

    #[must_use]
    pub fn finish(mut self) -> Vec<u8> {
        if self.filled > 0 {
            self.buckets.push(self.current);
        }
        let len = self.buckets.len();
        if len == 0 {
            return vec![0; WAVEFORM_PEAKS];
        }
        (0..WAVEFORM_PEAKS)
            .map(|i| {
                let start = (i * len / WAVEFORM_PEAKS).min(len - 1);
                let end = ((i + 1) * len / WAVEFORM_PEAKS).clamp(start + 1, len);
                let peak = self.buckets[start..end].iter().max().copied().unwrap_or(0);
                u8::try_from(u32::from(peak) * 255 / 32_768).unwrap_or(u8::MAX)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "[Parsed_ebur128_1 @ 0x1] Summary:

  Integrated loudness:
    I:         -27.8 LUFS
    Threshold: -37.8 LUFS

  Loudness range:
    LRA:        20.0 LU
    Threshold: -47.8 LUFS

  True peak:
    Peak:      -24.1 dBFS
[out#0/null @ 0x2] video:0KiB audio:258KiB";

    #[test]
    fn the_summary_gives_loudness_and_linear_peak() {
        let loudness = parse_summary(LOG).unwrap();
        assert_eq!(loudness.integrated_lufs, Some(-27.8));
        assert!((loudness.true_peak - 0.0624).abs() < 0.0001, "{loudness:?}");
        assert_eq!(gain_db(-27.8), 9.8);
        assert_eq!(gain_db(-21.234_567), 3.23);
    }

    #[test]
    fn silence_has_no_loudness_and_no_peak() {
        let silent = LOG
            .replace("-27.8 LUFS", "-70.0 LUFS")
            .replace("-24.1 dBFS", "-inf dBFS");
        let loudness = parse_summary(&silent).unwrap();
        assert_eq!(loudness.integrated_lufs, None);
        assert!(loudness.true_peak.abs() < f64::EPSILON);
        assert!(loudness.energy().abs() < f64::EPSILON);
        assert_eq!(gain_from_energy(0.0), None);
    }

    #[test]
    fn a_log_without_a_complete_summary_is_rejected() {
        assert_eq!(parse_summary("I: -20.0 LUFS\nPeak: -1.0 dBFS"), None);
        assert_eq!(parse_summary("Summary:\n I: -20.0 LUFS"), None);
    }

    #[test]
    fn album_gain_of_equal_tracks_is_their_track_gain() {
        let track = Loudness {
            integrated_lufs: Some(-14.0),
            true_peak: 1.0,
        };
        let gain = gain_from_energy(track.energy()).unwrap();
        assert!((gain - gain_db(-14.0)).abs() < 1e-9, "{gain}");
    }

    fn samples(values: &[i16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn peaks_cover_the_whole_track_in_order() {
        let mut quiet_then_loud = vec![100_i16; SAMPLES_PER_BUCKET * 1000];
        quiet_then_loud.extend(vec![i16::MIN; SAMPLES_PER_BUCKET * 1000]);
        let mut peaks = Peaks::default();
        for chunk in samples(&quiet_then_loud).chunks(333) {
            peaks.push(chunk);
        }
        let peaks = peaks.finish();
        assert_eq!(peaks.len(), WAVEFORM_PEAKS);
        assert_eq!(peaks[0], 0);
        assert_eq!(peaks[WAVEFORM_PEAKS / 2 - 1], 0);
        assert_eq!(peaks[WAVEFORM_PEAKS / 2], 255);
        assert_eq!(peaks[WAVEFORM_PEAKS - 1], 255);
    }

    #[test]
    fn short_and_empty_audio_still_fill_every_peak() {
        let mut short = Peaks::default();
        short.push(&samples(&[16_384, -16_384, 0]));
        assert_eq!(short.finish(), vec![127; WAVEFORM_PEAKS]);
        assert_eq!(Peaks::default().finish(), vec![0; WAVEFORM_PEAKS]);
    }
}
