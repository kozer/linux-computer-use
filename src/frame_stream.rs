//! Continuous low-latency frame buffer (`grim -t ppm`) and visual change watcher.
//!
//! Spawning `grim -` as PNG spends ~400ms CPU compressing dual-monitor buffers.
//! Capturing raw P6 PPM (`grim -t ppm -`) is ~5× faster (~100ms full desktop,
//! ~45ms single region), and downsampling to a 64×36 luminance fingerprint lets
//! us detect screen changes or UI settle in <1ms per frame.

use anyhow::{anyhow, bail, Context, Result};
use image::{codecs::jpeg::JpegEncoder, ColorType, ImageEncoder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{process::Command, time::sleep};

const FP_W: usize = 64;
const FP_H: usize = 36;
const FP_LEN: usize = FP_W * FP_H;
const LUMA_DIFF_DELTA: u8 = 12;
const PPM_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_PPM_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_IDLE_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub(crate) struct RawPpmFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub captured_at: Instant,
    pub fingerprint: FrameFingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameFingerprint {
    pub luma: [u8; FP_LEN],
}

impl FrameFingerprint {
    pub(crate) fn from_rgb(width: u32, height: u32, rgb: &[u8]) -> Self {
        let mut luma = [0u8; FP_LEN];
        let w = width as usize;
        let h = height as usize;
        if w == 0 || h == 0 || rgb.len() < w * h * 3 {
            return Self { luma };
        }
        for gy in 0..FP_H {
            let py = ((gy * h + h / 2) / FP_H).min(h - 1);
            let row_off = py * w * 3;
            for gx in 0..FP_W {
                let px = ((gx * w + w / 2) / FP_W).min(w - 1);
                let off = row_off + px * 3;
                let r = rgb[off] as u32;
                let g = rgb[off + 1] as u32;
                let b = rgb[off + 2] as u32;
                // Fast Rec.601 luma approximation: (77R + 150G + 29B) >> 8
                luma[gy * FP_W + gx] = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            }
        }
        Self { luma }
    }

    /// Fraction of sampled grid cells whose luminance differs by more than `LUMA_DIFF_DELTA`.
    pub(crate) fn diff_ratio(&self, other: &Self) -> f32 {
        let changed = self
            .luma
            .iter()
            .zip(other.luma.iter())
            .filter(|(&a, &b)| a.abs_diff(b) > LUMA_DIFF_DELTA)
            .count();
        changed as f32 / FP_LEN as f32
    }
}

/// Parse a binary P6 PPM buffer (`P6\n<w> <h>\n255\n<rgb...>`).
pub(crate) fn parse_ppm_p6(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut i = 0usize;
    let len = data.len();

    let next_token = |idx: &mut usize| -> Result<&str> {
        while *idx < len {
            let b = data[*idx];
            if b == b'#' {
                while *idx < len && data[*idx] != b'\n' {
                    *idx += 1;
                }
            } else if b.is_ascii_whitespace() {
                *idx += 1;
            } else {
                break;
            }
        }
        let start = *idx;
        while *idx < len && !data[*idx].is_ascii_whitespace() && data[*idx] != b'#' {
            *idx += 1;
        }
        if *idx == start {
            bail!("unexpected EOF in PPM header");
        }
        std::str::from_utf8(&data[start..*idx]).context("non-UTF8 PPM header token")
    };

    let magic = next_token(&mut i)?;
    if magic != "P6" {
        bail!("unsupported PPM magic {magic:?} (expected P6)");
    }
    let width: u32 = next_token(&mut i)?.parse().context("invalid PPM width")?;
    let height: u32 = next_token(&mut i)?.parse().context("invalid PPM height")?;
    let maxval: u32 = next_token(&mut i)?.parse().context("invalid PPM maxval")?;
    if maxval != 255 {
        bail!("unsupported PPM maxval {maxval} (expected 255)");
    }
    if i >= len || !data[i].is_ascii_whitespace() {
        bail!("missing whitespace after PPM maxval");
    }
    i += 1;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| anyhow!("PPM dimensions overflow"))?;
    if len.saturating_sub(i) < expected {
        bail!(
            "truncated PPM body: expected {expected} bytes, got {}",
            len.saturating_sub(i)
        );
    }
    Ok((width, height, data[i..i + expected].to_vec()))
}

/// Capture one raw PPM frame via `grim -t ppm [-g <region>] -`.
pub(crate) async fn capture_ppm_grim(region: Option<&str>) -> Result<RawPpmFrame> {
    let mut cmd = Command::new("grim");
    cmd.args(["-t", "ppm"]);
    if let Some(geom) = region.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.args(["-g", geom]);
    }
    cmd.arg("-");
    let output =
        crate::command_runner::output_with_limit(cmd, "grim ppm frame", PPM_TIMEOUT, MAX_PPM_BYTES)
            .await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("grim -t ppm exited with {}: {stderr}", output.status);
    }
    let bytes = output.stdout;
    tokio::task::spawn_blocking(move || {
        let (width, height, rgb) = parse_ppm_p6(&bytes)?;
        let fingerprint = FrameFingerprint::from_rgb(width, height, &rgb);
        Ok(RawPpmFrame {
            width,
            height,
            rgb,
            captured_at: Instant::now(),
            fingerprint,
        })
    })
    .await
    .context("PPM decode task panicked")?
}

/// Encode a raw RGB frame to JPEG (downscaling to <= max_width if needed for fast LLM vision).
pub(crate) fn encode_frame_jpeg(
    width: u32,
    height: u32,
    rgb: &[u8],
    max_width: u32,
    quality: u8,
) -> Result<(Vec<u8>, u32, u32)> {
    let (out_w, out_h, out_rgb) = if max_width > 0 && width > max_width {
        let img = image::RgbImage::from_raw(width, height, rgb.to_vec())
            .ok_or_else(|| anyhow!("invalid RGB buffer dimensions"))?;
        let new_h = ((height as u64 * max_width as u64) / width as u64).max(1) as u32;
        let resized = image::imageops::resize(
            &img,
            max_width,
            new_h,
            image::imageops::FilterType::Triangle,
        );
        (max_width, new_h, resized.into_raw())
    } else {
        (width, height, rgb.to_vec())
    };
    let mut buf = Vec::with_capacity(128 * 1024);
    let encoder = JpegEncoder::new_with_quality(&mut buf, quality.clamp(30, 95));
    encoder
        .write_image(&out_rgb, out_w, out_h, ColorType::Rgb8.into())
        .context("encode frame JPEG")?;
    Ok((buf, out_w, out_h))
}

#[derive(Debug, Default)]
struct StreamInner {
    generation: u64,
    running: bool,
    fps: f32,
    region: Option<String>,
    frames_captured: u64,
    last_change_ratio: f32,
    last_accessed: Option<Instant>,
    latest: Option<RawPpmFrame>,
    last_error: Option<String>,
}

/// Background continuous screen frame buffer with idle auto-stop.
#[derive(Debug)]
pub(crate) struct FrameStream {
    inner: Arc<Mutex<StreamInner>>,
    stop_flag: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl Default for FrameStream {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StreamInner::default())),
            stop_flag: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct WatchStatus {
    pub ok: bool,
    pub running: bool,
    pub fps: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub frames_captured: u64,
    pub last_change_ratio: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl FrameStream {
    pub(crate) fn status(&self) -> WatchStatus {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        WatchStatus {
            ok: true,
            running: g.running,
            fps: g.fps,
            region: g.region.clone(),
            frames_captured: g.frames_captured,
            last_change_ratio: g.last_change_ratio,
            frame_age_ms: g
                .latest
                .as_ref()
                .map(|f| f.captured_at.elapsed().as_millis() as u64),
            width: g.latest.as_ref().map(|f| f.width),
            height: g.latest.as_ref().map(|f| f.height),
            last_error: g.last_error.clone(),
        }
    }

    pub(crate) fn stop(&self) {
        if let Ok(mut flag_slot) = self.stop_flag.lock() {
            if let Some(flag) = flag_slot.take() {
                flag.store(true, Ordering::Release);
            }
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.generation = g.generation.wrapping_add(1);
        g.running = false;
        g.latest = None;
    }

    fn record_frame_for_generation(
        inner: &Mutex<StreamInner>,
        generation: u64,
        frame: RawPpmFrame,
    ) -> bool {
        let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation {
            return false;
        }
        let ratio = g
            .latest
            .as_ref()
            .map(|prev| prev.fingerprint.diff_ratio(&frame.fingerprint))
            .unwrap_or(1.0);
        g.last_change_ratio = ratio;
        g.frames_captured += 1;
        g.latest = Some(frame);
        g.last_error = None;
        true
    }

    fn record_error_for_generation(
        inner: &Mutex<StreamInner>,
        generation: u64,
        error: String,
    ) -> bool {
        let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation {
            return false;
        }
        g.last_error = Some(error);
        true
    }

    fn mark_stopped_for_generation(inner: &Mutex<StreamInner>, generation: u64) -> bool {
        let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation {
            return false;
        }
        g.running = false;
        true
    }

    pub(crate) fn start(
        &self,
        fps: f32,
        region: Option<String>,
        idle_timeout_secs: u64,
        indicator: Option<Arc<crate::indicator::Indicator>>,
    ) -> WatchStatus {
        self.stop();
        let fps = fps.clamp(0.5, 8.0);
        let idle = Duration::from_secs(idle_timeout_secs.clamp(5, 600));
        let stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut slot) = self.stop_flag.lock() {
            *slot = Some(Arc::clone(&stop));
        }
        let generation = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.generation = g.generation.wrapping_add(1);
            g.running = true;
            g.fps = fps;
            g.region = region.clone();
            g.last_accessed = Some(Instant::now());
            g.latest = None;
            g.last_error = None;
            g.generation
        };
        let inner = Arc::clone(&self.inner);
        let interval = Duration::from_secs_f32(1.0 / fps);
        let _ = indicator;
        tokio::spawn(async move {
            while !stop.load(Ordering::Acquire) {
                let tick_start = Instant::now();
                let (still_current, timed_out) = {
                    let g = inner.lock().unwrap_or_else(|e| e.into_inner());
                    (
                        g.generation == generation,
                        g.last_accessed.is_some_and(|t| t.elapsed() >= idle),
                    )
                };
                if !still_current || timed_out {
                    break;
                }
                // Do not hold the indicator overlay in the continuous background
                // loop: hiding/showing on every frame at up to 8 fps would flicker
                // or keep the overlay hidden continuously. One-off captures and
                // `wait_for_change` take the hold explicitly.
                let capture = capture_ppm_grim(region.as_deref()).await;
                if stop.load(Ordering::Acquire) {
                    break;
                }
                match capture {
                    Ok(frame) => {
                        if !Self::record_frame_for_generation(&inner, generation, frame) {
                            break;
                        }
                    }
                    Err(err) => {
                        if !Self::record_error_for_generation(&inner, generation, format!("{err:#}"))
                        {
                            break;
                        }
                    }
                }
                let wait = interval.saturating_sub(tick_start.elapsed());
                if !wait.is_zero() {
                    sleep(wait).await;
                }
            }
            Self::mark_stopped_for_generation(&inner, generation);
        });
        self.status()
    }

    /// Return the cached frame if newer than `max_age_ms`, else capture one fresh PPM frame.
    pub(crate) async fn latest_or_capture(
        &self,
        max_age_ms: u64,
        region: Option<&str>,
        indicator: Option<&crate::indicator::Indicator>,
    ) -> Result<(RawPpmFrame, bool)> {
        let cached = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.last_accessed = Some(Instant::now());
            let same_region = g.region.as_deref() == region;
            if same_region {
                g.latest
                    .as_ref()
                    .filter(|f| f.captured_at.elapsed().as_millis() as u64 <= max_age_ms)
                    .cloned()
            } else {
                None
            }
        };
        if let Some(frame) = cached {
            return Ok((frame, true));
        }
        let _hold = match indicator {
            Some(ind) => match ind.hold_for_capture().await {
                Ok(hold) => Some(hold),
                Err(error) => {
                    let message =
                        format!("could not hide indicator overlay before capture: {error:#}");
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.last_error = Some(message.clone());
                    return Err(anyhow!(message));
                }
            },
            None => None,
        };
        let frame = capture_ppm_grim(region).await?;
        Ok((frame, false))
    }
}

/// Parse a `grim -g` geometry string `"X,Y WxH"` into `(x, y, width, height)`.
pub(crate) fn parse_grim_region(region: &str) -> Option<(i32, i32, u32, u32)> {
    let mut parts = region.split_whitespace();
    let origin = parts.next()?;
    let size = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (x, y) = origin.split_once(',')?;
    let (w, h) = size.split_once('x')?;
    let x: i32 = x.parse().ok()?;
    let y: i32 = y.parse().ok()?;
    let w: u32 = w.parse().ok()?;
    let h: u32 = h.parse().ok()?;
    (w > 0 && h > 0).then_some((x, y, w, h))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WatchAction {
    Start,
    Stop,
    Status,
    Latest,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct WatchScreenParams {
    /// Action: `start` background buffer, `stop` it, inspect `status`, or fetch `latest` warm frame.
    pub action: WatchAction,
    /// Capture rate for `start` (0.5 to 8.0 FPS, default 2.0).
    #[serde(default)]
    pub fps: Option<f32>,
    /// Optional `grim` geometry region `"X,Y WxH"` (default: full desktop).
    #[serde(default)]
    pub region: Option<String>,
    /// Maximum cached frame age in ms for `latest` (default 600ms).
    #[serde(default)]
    pub max_age_ms: Option<u64>,
    /// Auto-stop buffer after this many idle seconds (default 60, max 600).
    #[serde(default)]
    pub idle_timeout_secs: Option<u64>,
    /// Max image width in pixels for `latest` JPEG encoding (default 1920).
    #[serde(default)]
    pub max_width: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WaitMode {
    Change,
    Settle,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(crate) struct WaitForChangeParams {
    /// `change` (default): wait until pixels change past `threshold`. `settle`: wait until the screen stops changing for `settle_ms`.
    #[serde(default)]
    pub mode: Option<WaitMode>,
    /// Optional `grim` geometry region `"X,Y WxH"` (default: full desktop).
    #[serde(default)]
    pub region: Option<String>,
    /// Polling rate in FPS (0.5 to 8.0, default 4.0).
    #[serde(default)]
    pub fps: Option<f32>,
    /// Minimum changed-block fraction (0.001..=1.0, default 0.015 = 1.5% of screen).
    #[serde(default)]
    pub threshold: Option<f32>,
    /// Maximum wait time in milliseconds (default 10000, max 60000).
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Quiet window in milliseconds for `mode="settle"` (default 500ms).
    #[serde(default)]
    pub settle_ms: Option<u64>,
    /// Include the final frame as a JPEG image block (default true).
    #[serde(default)]
    pub include_image: Option<bool>,
    /// Max image width in pixels when `include_image=true` (default 1920).
    #[serde(default)]
    pub max_width: Option<u32>,
}

pub(crate) struct WaitOutcome {
    pub triggered: bool,
    pub mode: WaitMode,
    pub changed_ratio: f32,
    pub elapsed_ms: u64,
    pub frames_checked: u32,
    pub interrupted_by: Option<&'static str>,
    pub final_frame: RawPpmFrame,
}

pub(crate) async fn run_wait_for_change(
    params: &WaitForChangeParams,
    indicator: Option<&crate::indicator::Indicator>,
) -> Result<WaitOutcome> {
    let region = params.region.clone();
    run_wait_for_change_with(params, move || {
        let region = region.clone();
        async move {
            let _hold = match indicator {
                Some(ind) => Some(
                    ind.hold_for_capture()
                        .await
                        .context("could not hide indicator overlay before capture")?,
                ),
                None => None,
            };
            capture_ppm_grim(region.as_deref()).await
        }
    })
    .await
}

async fn run_wait_for_change_with<F, Fut>(
    params: &WaitForChangeParams,
    mut capture: F,
) -> Result<WaitOutcome>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<RawPpmFrame>>,
{
    const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(100);
    const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(1);

    let mode = params.mode.unwrap_or(WaitMode::Change);
    let fps = params.fps.unwrap_or(4.0).clamp(0.5, 8.0);
    let threshold = params.threshold.unwrap_or(0.015).clamp(0.001, 1.0);
    let timeout = Duration::from_millis(params.timeout_ms.unwrap_or(10_000).clamp(200, 60_000));
    let settle_window = Duration::from_millis(params.settle_ms.unwrap_or(500).clamp(100, 15_000));
    let interval = Duration::from_secs_f32(1.0 / fps);

    let guard = crate::human_interrupt::HumanInterruptGuard::start(false);
    let started = Instant::now();
    let mut backoff = INITIAL_RETRY_BACKOFF;
    let baseline = loop {
        match capture().await {
            Ok(frame) => break frame,
            Err(err) => {
                if guard.interrupted().is_some() {
                    return Err(err.context("wait_for_change interrupted before baseline capture"));
                }
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(err.context("wait_for_change failed to capture a baseline frame before deadline"));
                }
                sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_RETRY_BACKOFF);
            }
        }
    };
    backoff = INITIAL_RETRY_BACKOFF;
    let mut prev_fp = baseline.fingerprint.clone();
    let mut latest = baseline;
    let mut quiet_since = Instant::now();
    let mut frames_checked = 1u32;
    let mut last_ratio = 0.0f32;

    while started.elapsed() < timeout {
        if let Some(reason) = guard.interrupted() {
            return Ok(WaitOutcome {
                triggered: false,
                mode,
                changed_ratio: last_ratio,
                elapsed_ms: started.elapsed().as_millis() as u64,
                frames_checked,
                interrupted_by: Some(reason.as_str()),
                final_frame: latest,
            });
        }
        let tick = Instant::now();
        let frame = match capture().await {
            Ok(frame) => {
                backoff = INITIAL_RETRY_BACKOFF;
                frame
            }
            Err(_) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_RETRY_BACKOFF);
                continue;
            }
        };
        frames_checked += 1;
        let ratio = match mode {
            WaitMode::Change => latest.fingerprint.diff_ratio(&frame.fingerprint),
            WaitMode::Settle => prev_fp.diff_ratio(&frame.fingerprint),
        };
        last_ratio = ratio;
        match mode {
            WaitMode::Change => {
                if ratio >= threshold {
                    return Ok(WaitOutcome {
                        triggered: true,
                        mode,
                        changed_ratio: ratio,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        frames_checked,
                        interrupted_by: None,
                        final_frame: frame,
                    });
                }
            }
            WaitMode::Settle => {
                prev_fp = frame.fingerprint.clone();
                latest = frame;
                if ratio >= threshold {
                    quiet_since = Instant::now();
                } else if quiet_since.elapsed() >= settle_window {
                    return Ok(WaitOutcome {
                        triggered: true,
                        mode,
                        changed_ratio: ratio,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        frames_checked,
                        interrupted_by: None,
                        final_frame: latest,
                    });
                }
            }
        }
        let wait = interval.saturating_sub(tick.elapsed());
        if !wait.is_zero() {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            sleep(wait.min(remaining)).await;
        }
    }

    Ok(WaitOutcome {
        triggered: false,
        mode,
        changed_ratio: last_ratio,
        elapsed_ms: started.elapsed().as_millis() as u64,
        frames_checked,
        interrupted_by: None,
        final_frame: latest,
    })
}

pub(crate) fn default_idle_secs() -> u64 {
    DEFAULT_IDLE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ppm(w: u32, h: u32, fill: [u8; 3]) -> Vec<u8> {
        let mut out = format!("P6\n# comment line\n{w} {h}\n255\n").into_bytes();
        for _ in 0..(w * h) {
            out.extend_from_slice(&fill);
        }
        out
    }

    #[test]
    fn parse_ppm_p6_handles_comments_and_rgb_body() {
        let ppm = make_ppm(4, 3, [10, 20, 30]);
        let (w, h, rgb) = parse_ppm_p6(&ppm).expect("parse ppm");
        assert_eq!((w, h), (4, 3));
        assert_eq!(rgb.len(), 4 * 3 * 3);
        assert_eq!(&rgb[0..3], &[10, 20, 30]);
    }

    #[test]
    fn fingerprint_diff_detects_identical_and_changed_frames() {
        let black = vec![0u8; 64 * 36 * 3];
        let mut half_white = black.clone();
        for px in half_white.chunks_exact_mut(3).take((64 * 36) / 2) {
            px.copy_from_slice(&[255, 255, 255]);
        }
        let fp1 = FrameFingerprint::from_rgb(64, 36, &black);
        let fp2 = FrameFingerprint::from_rgb(64, 36, &black);
        let fp3 = FrameFingerprint::from_rgb(64, 36, &half_white);
        assert_eq!(fp1.diff_ratio(&fp2), 0.0);
        assert!((fp1.diff_ratio(&fp3) - 0.5).abs() < 0.02);
    }

    #[test]
    fn encode_frame_jpeg_produces_valid_jpeg_header() {
        let rgb = vec![120u8; 320 * 180 * 3];
        let (jpg, w, h) = encode_frame_jpeg(320, 180, &rgb, 160, 80).expect("jpeg");
        assert_eq!((w, h), (160, 90));
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);
    }

    fn dummy_frame(fill: u8) -> RawPpmFrame {
        let rgb = vec![fill; 64 * 36 * 3];
        let fingerprint = FrameFingerprint::from_rgb(64, 36, &rgb);
        RawPpmFrame {
            width: 64,
            height: 36,
            rgb,
            captured_at: Instant::now(),
            fingerprint,
        }
    }

    #[test]
    fn generation_guard_blocks_stale_writes_and_stop_clears_latest() {
        let stream = FrameStream::default();
        let gen1 = {
            let mut g = stream.inner.lock().unwrap();
            g.generation = g.generation.wrapping_add(1);
            g.running = true;
            g.region = Some("0,0 100x100".to_string());
            g.generation
        };
        assert!(FrameStream::record_frame_for_generation(
            &stream.inner,
            gen1,
            dummy_frame(10)
        ));
        assert!(stream.status().width.is_some());

        // Stop must bump generation, clear latest, and mark not running.
        stream.stop();
        let st = stream.status();
        assert!(!st.running);
        assert!(st.width.is_none());

        // Start a new generation for a different region.
        let gen2 = {
            let mut g = stream.inner.lock().unwrap();
            g.generation = g.generation.wrapping_add(1);
            g.running = true;
            g.region = Some("200,200 100x100".to_string());
            g.generation
        };
        assert_ne!(gen1, gen2);

        // A stale task from gen1 must NOT write a frame or clear `running` for gen2.
        assert!(!FrameStream::record_frame_for_generation(
            &stream.inner,
            gen1,
            dummy_frame(200)
        ));
        assert!(!FrameStream::mark_stopped_for_generation(
            &stream.inner,
            gen1
        ));
        let st2 = stream.status();
        assert!(st2.running);
        assert!(st2.width.is_none());
    }

    #[tokio::test]
    async fn wait_for_change_retries_transient_capture_errors() {
        let params = WaitForChangeParams {
            mode: Some(WaitMode::Change),
            region: None,
            fps: Some(8.0),
            threshold: Some(0.1),
            timeout_ms: Some(2_000),
            settle_ms: None,
            include_image: Some(false),
            max_width: None,
        };
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let outcome = run_wait_for_change_with(&params, move || {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                match n {
                    0 | 1 => bail!("transient baseline failure"),
                    2 => Ok(dummy_frame(0)),
                    3 => bail!("transient loop failure"),
                    _ => Ok(dummy_frame(255)),
                }
            }
        })
        .await
        .expect("transient errors should be retried");
        assert!(outcome.triggered);
        assert!(outcome.changed_ratio >= 0.9);
        assert_eq!(outcome.frames_checked, 2);
    }
}
