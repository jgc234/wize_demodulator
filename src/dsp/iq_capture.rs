use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use num_complex::Complex32;

const PRE_ROLL_MILLISECONDS: u64 = 10;
const POST_ROLL_MILLISECONDS: u64 = 10;
const PREAMBLE_BITS: u64 = 16;
const SYNC_BITS: u64 = 16;
const LENGTH_FIELD_BITS: u64 = 8;
const MAX_LENGTH_BYTES: u64 = u8::MAX as u64;
const CAPTURE_FRAME_COUNT: u64 = 2;
const POWER_WINDOW_MILLISECONDS: u64 = 1;
const NOISE_TIME_CONSTANT_SECONDS: f64 = 1.0;
const SIGNAL_TO_NOISE_RATIO: f64 = 4.0;
const RELEASE_RATIO: f64 = 1.2;
const MINIMUM_POWER: f64 = 1.0e-9;

struct ActiveCapture {
    timestamp: DateTime<Utc>,
    samples: Vec<Complex32>,
    noise_power: f64,
    signal_power_sum: f64,
    signal_sample_count: u64,
    measuring_signal: bool,
}

impl ActiveCapture {
    fn add_sample(&mut self, sample: Complex32, signal_active: bool) {
        self.samples.push(sample);
        if self.measuring_signal {
            if signal_active {
                self.signal_power_sum += f64::from(sample.norm_sqr());
                self.signal_sample_count += 1;
            } else {
                self.measuring_signal = false;
            }
        }
    }

    fn rounded_snr_db(&self) -> i32 {
        let signal_power = self.signal_power_sum / self.signal_sample_count as f64;
        (10.0 * (signal_power / self.noise_power.max(MINIMUM_POWER)).log10()).round() as i32
    }
}

struct PeakDetector {
    power_window: VecDeque<f64>,
    power_sum: f64,
    window_samples: usize,
    noise_floor: Option<f64>,
    noise_alpha: f64,
    release_samples: usize,
    below_release_samples: usize,
    signal_active: bool,
}

impl PeakDetector {
    fn new(sample_rate: u32) -> Self {
        let sample_rate = u64::from(sample_rate);
        let window_samples = sample_rate
            .checked_mul(POWER_WINDOW_MILLISECONDS)
            .expect("power window sample count overflow")
            .div_ceil(1_000)
            .try_into()
            .expect("power window sample count must fit in memory");
        let release_samples = sample_rate
            .div_ceil(100)
            .try_into()
            .expect("release sample count must fit in memory");

        Self {
            power_window: VecDeque::with_capacity(window_samples),
            power_sum: 0.0,
            window_samples,
            noise_floor: None,
            noise_alpha: 1.0 - (-1.0 / (sample_rate as f64 * NOISE_TIME_CONSTANT_SECONDS)).exp(),
            release_samples,
            below_release_samples: 0,
            signal_active: false,
        }
    }

    fn update(&mut self, sample: Complex32) -> bool {
        let power = f64::from(sample.norm_sqr());
        self.power_window.push_back(power);
        self.power_sum += power;
        if self.power_window.len() > self.window_samples {
            self.power_sum -= self
                .power_window
                .pop_front()
                .expect("power window is non-empty");
        }

        if self.power_window.len() < self.window_samples {
            return false;
        }

        let average_power = self.power_sum / self.window_samples as f64;
        let Some(noise_floor) = self.noise_floor else {
            self.noise_floor = Some(average_power);
            return false;
        };
        let trigger_level = (noise_floor * SIGNAL_TO_NOISE_RATIO).max(MINIMUM_POWER);
        let release_level = (noise_floor * RELEASE_RATIO).max(MINIMUM_POWER);

        if self.signal_active {
            if average_power <= release_level {
                self.below_release_samples += 1;
                if self.below_release_samples >= self.release_samples {
                    self.signal_active = false;
                    self.below_release_samples = 0;
                }
            } else {
                self.below_release_samples = 0;
            }

            return false;
        }

        if average_power > trigger_level {
            self.signal_active = true;
            self.below_release_samples = 0;
            return true;
        }

        self.noise_floor = Some(noise_floor + self.noise_alpha * (average_power - noise_floor));
        false
    }
}

pub struct IqCapture {
    sample_rate: u32,
    start_time: DateTime<Utc>,
    samples_seen: u64,
    pre_roll_samples: usize,
    capture_samples: usize,
    history: VecDeque<Complex32>,
    detector: PeakDetector,
    active_captures: Vec<ActiveCapture>,
    output_directory: PathBuf,
}

impl IqCapture {
    pub fn with_start_time(sample_rate: u32, symbol_rate: u32, start_time: DateTime<Utc>) -> Self {
        Self::with_output_directory(
            sample_rate,
            symbol_rate,
            start_time,
            PathBuf::from("captures"),
        )
    }

    fn with_output_directory(
        sample_rate: u32,
        symbol_rate: u32,
        start_time: DateTime<Utc>,
        output_directory: PathBuf,
    ) -> Self {
        assert!(
            sample_rate > 0,
            "Capture sample rate must be greater than zero"
        );
        assert!(
            symbol_rate > 0,
            "Capture symbol rate must be greater than zero"
        );

        let sample_rate_u64 = u64::from(sample_rate);
        let pre_roll_samples = sample_rate_u64
            .checked_mul(PRE_ROLL_MILLISECONDS)
            .expect("pre-roll sample count overflow")
            .div_ceil(1_000) as usize;
        let frame_bits = PREAMBLE_BITS + SYNC_BITS + LENGTH_FIELD_BITS + MAX_LENGTH_BYTES * 8;
        let frame_samples = frame_bits
            .checked_mul(sample_rate_u64)
            .expect("frame sample count overflow")
            .div_ceil(u64::from(symbol_rate));
        let post_roll_samples = sample_rate_u64
            .checked_mul(POST_ROLL_MILLISECONDS)
            .expect("post-roll sample count overflow")
            .div_ceil(1_000);
        let frame_capture_samples = frame_samples
            .checked_mul(CAPTURE_FRAME_COUNT)
            .and_then(|samples| samples.checked_add(post_roll_samples))
            .expect("capture sample count overflow");
        let capture_samples = pre_roll_samples
            .checked_add(
                usize::try_from(frame_capture_samples)
                    .expect("capture sample count must fit in memory"),
            )
            .expect("capture sample count overflow");

        Self {
            sample_rate,
            start_time,
            samples_seen: 0,
            pre_roll_samples,
            capture_samples,
            history: VecDeque::with_capacity(pre_roll_samples),
            detector: PeakDetector::new(sample_rate),
            active_captures: Vec::new(),
            output_directory,
        }
    }

    pub fn process(&mut self, samples: &[Complex32]) -> io::Result<()> {
        for sample in samples.iter().copied() {
            let trigger = self.detector.update(sample);
            let signal_active = self.detector.signal_active;
            let sample_power = f64::from(sample.norm_sqr());

            for capture in &mut self.active_captures {
                capture.add_sample(sample, signal_active);
            }

            if trigger {
                let mut captured_samples = Vec::with_capacity(self.capture_samples);
                captured_samples.extend(self.history.iter().copied());
                captured_samples.push(sample);
                let timestamp = self.timestamp_for_sample(self.samples_seen);
                log::info!(
                    "Wideband signal power threshold crossed; starting IQ capture at {}",
                    timestamp.to_rfc3339()
                );
                self.active_captures.push(ActiveCapture {
                    timestamp,
                    samples: captured_samples,
                    noise_power: self.detector.noise_floor.unwrap_or(MINIMUM_POWER),
                    signal_power_sum: sample_power,
                    signal_sample_count: 1,
                    measuring_signal: true,
                });
            }

            if self.history.len() == self.pre_roll_samples {
                self.history.pop_front();
            }
            self.history.push_back(sample);

            let mut index = 0;
            while index < self.active_captures.len() {
                if self.active_captures[index].samples.len() >= self.capture_samples {
                    let capture = self.active_captures.remove(index);
                    self.write_capture(capture)?;
                } else {
                    index += 1;
                }
            }

            self.samples_seen = self
                .samples_seen
                .checked_add(1)
                .ok_or_else(|| io::Error::other("capture sample counter overflow"))?;
        }

        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<()> {
        let captures = std::mem::take(&mut self.active_captures);
        for capture in captures {
            self.write_capture(capture)?;
        }
        Ok(())
    }

    fn timestamp_for_sample(&self, sample_index: u64) -> DateTime<Utc> {
        let nanoseconds =
            (u128::from(sample_index) * 1_000_000_000 / u128::from(self.sample_rate)) as i64;
        self.start_time + Duration::nanoseconds(nanoseconds)
    }

    fn write_capture(&self, capture: ActiveCapture) -> io::Result<()> {
        fs::create_dir_all(&self.output_directory)?;

        let timestamp = capture.timestamp.format("%Y-%m-%dT%H-%M-%S%.3fZ");
        let snr_db = capture.rounded_snr_db();
        let mut sequence = 0_u64;
        loop {
            let suffix = if sequence == 0 {
                String::new()
            } else {
                format!("_{sequence}")
            };
            let path = self.output_directory.join(format!(
                "{timestamp}_wideband_{}sps_snr{snr_db}dB{suffix}.cf32",
                self.sample_rate,
            ));

            let file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    sequence = sequence.checked_add(1).ok_or_else(|| {
                        io::Error::other("unable to find a unique capture filename")
                    })?;
                    continue;
                }
                Err(error) => return Err(error),
            };

            let write_result = write_cf32(&mut BufWriter::new(file), &capture.samples);
            if let Err(error) = write_result {
                if let Err(cleanup_error) = fs::remove_file(&path) {
                    log::error!(
                        "Failed to remove incomplete IQ capture {}: {}",
                        path.display(),
                        cleanup_error
                    );
                }
                return Err(error);
            }

            log::info!(
                "Saved {} wideband complex samples to {}",
                capture.samples.len(),
                path.display()
            );
            return Ok(());
        }
    }
}

fn write_cf32(writer: &mut impl Write, samples: &[Complex32]) -> io::Result<()> {
    for sample in samples {
        writer.write_all(&sample.re.to_le_bytes())?;
        writer.write_all(&sample.im.to_le_bytes())?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::{write_cf32, IqCapture, PeakDetector, CAPTURE_FRAME_COUNT};
    use chrono::Utc;
    use num_complex::Complex32;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn detects_a_power_rise_and_rearms_after_signal_drops() {
        let sample_rate = 48_000;
        let mut detector = PeakDetector::new(sample_rate);

        for _ in 0..48 {
            assert!(!detector.update(Complex32::new(0.1, 0.0)));
        }

        let mut detected = false;
        for _ in 0..48 {
            detected |= detector.update(Complex32::new(0.25, 0.0));
        }
        assert!(detected);

        for _ in 0..600 {
            assert!(!detector.update(Complex32::new(0.1, 0.0)));
        }

        let mut detected_again = false;
        for _ in 0..48 {
            detected_again |= detector.update(Complex32::new(0.25, 0.0));
        }
        assert!(detected_again);
    }

    #[test]
    fn ignores_power_rises_below_the_trigger_threshold() {
        let mut detector = PeakDetector::new(48_000);

        for _ in 0..48 {
            assert!(!detector.update(Complex32::new(0.1, 0.0)));
        }

        for _ in 0..480 {
            assert!(!detector.update(Complex32::new(0.15, 0.0)));
        }
    }

    #[test]
    fn capture_duration_covers_maximum_frame_and_roll_margins() {
        let capture = IqCapture::with_start_time(48_000, 2_400, Utc::now());

        assert_eq!(capture.pre_roll_samples, 480);
        assert_eq!(capture.capture_samples, 84_160);
        assert_eq!(
            capture.capture_samples,
            capture.pre_roll_samples + CAPTURE_FRAME_COUNT as usize * (2_080 * 20) + 480
        );
    }

    #[test]
    fn writes_interleaved_little_endian_float_iq() {
        let samples = [Complex32::new(1.0, -0.5), Complex32::new(0.25, 0.0)];
        let mut bytes = Vec::new();

        write_cf32(&mut bytes, &samples).unwrap();

        let expected = [
            1.0_f32.to_le_bytes(),
            (-0.5_f32).to_le_bytes(),
            0.25_f32.to_le_bytes(),
            0.0_f32.to_le_bytes(),
        ]
        .concat();
        assert_eq!(bytes, expected);
    }

    #[test]
    fn saves_wideband_capture_as_timestamped_cf32() {
        let unique_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "wize-iq-capture-{}-{unique_id}",
            std::process::id()
        ));
        let mut capture =
            IqCapture::with_output_directory(48_000, 2_400, Utc::now(), directory.clone());

        capture
            .process(&vec![Complex32::new(0.1, 0.0); 480])
            .unwrap();
        let capture_samples = capture.capture_samples;
        capture
            .process(&vec![Complex32::new(0.5, 0.0); capture_samples])
            .unwrap();

        let mut files = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        let path = files.pop().unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(filename.contains("_wideband_48000sps_snr14dB.cf32"));
        assert_eq!(
            fs::metadata(path).unwrap().len(),
            u64::try_from(capture_samples).unwrap() * 8
        );

        fs::remove_dir_all(directory).unwrap();
    }
}
