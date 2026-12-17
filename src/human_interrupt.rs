//! Passive, non-grabbing human-input interrupt monitor for collaborative batches.
//!
//! Unlike [`crate::input_hold::InputHold`], this never calls `EVIOCGRAB` and
//! never delays or blocks physical keyboards or mice. It watches physical input
//! devices read-only while a batch runs:
//! - Double-tapping `Esc` within [`ESC_DOUBLE_TAP_WINDOW`] always aborts the
//!   batch immediately (`InterruptReason::EscapeDoubleTap`).
//! - When `yield_on_human_input` is enabled (via `COMPUTER_USE_LINUX_YIELD_ON_HUMAN_INPUT=1`
//!   or per-batch parameter), physical pointer motion or any key/button press
//!   immediately yields control back to the user.

use crate::input_hold::{classify, device_caps, event_device_paths};
use evdev::{Device, EventType, KeyCode, RelativeAxisCode};
use std::{
    env,
    io::ErrorKind,
    os::fd::AsRawFd,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) const YIELD_ENV: &str = "COMPUTER_USE_LINUX_YIELD_ON_HUMAN_INPUT";
const ESC_DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(500);
const MOUSE_YIELD_THRESHOLD: i32 = 24;
const MOUSE_TRAVEL_DECAY_WINDOW: Duration = Duration::from_millis(250);
const POLL_INTERVAL_MS: i32 = 15;
const KEY_ESC: u16 = KeyCode::KEY_ESC.0;
const EV_KEY: u16 = EventType::KEY.0;
const EV_REL: u16 = EventType::RELATIVE.0;
const REL_X: u16 = RelativeAxisCode::REL_X.0;
const REL_Y: u16 = RelativeAxisCode::REL_Y.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum InterruptReason {
    EscapeDoubleTap = 1,
    HumanMouse = 2,
    HumanKeyboard = 3,
}

impl InterruptReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::EscapeDoubleTap => "escape_double_tap",
            Self::HumanMouse => "human_mouse",
            Self::HumanKeyboard => "human_keyboard",
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::EscapeDoubleTap),
            2 => Some(Self::HumanMouse),
            3 => Some(Self::HumanKeyboard),
            _ => None,
        }
    }
}

pub(crate) fn yield_env_enabled() -> bool {
    matches!(
        env::var(YIELD_ENV)
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Pure, clock-injectable detector for `Esc×2` and optional human-takeover.
#[derive(Debug)]
pub(crate) struct InterruptDetector {
    yield_on_human_input: bool,
    last_esc: Option<Instant>,
    mouse_travel: i32,
    last_mouse_move: Option<Instant>,
}

impl InterruptDetector {
    pub(crate) fn new(yield_on_human_input: bool) -> Self {
        Self {
            yield_on_human_input,
            last_esc: None,
            mouse_travel: 0,
            last_mouse_move: None,
        }
    }

    pub(crate) fn feed(
        &mut self,
        kind: u16,
        code: u16,
        value: i32,
        now: Instant,
    ) -> Option<InterruptReason> {
        if kind == EV_KEY && value == 1 {
            if code == KEY_ESC {
                if let Some(prev) = self.last_esc {
                    if now.saturating_duration_since(prev) <= ESC_DOUBLE_TAP_WINDOW {
                        return Some(InterruptReason::EscapeDoubleTap);
                    }
                }
                self.last_esc = Some(now);
            }
            if self.yield_on_human_input {
                return Some(InterruptReason::HumanKeyboard);
            }
        } else if self.yield_on_human_input && kind == EV_REL && (code == REL_X || code == REL_Y) {
            if self
                .last_mouse_move
                .is_some_and(|prev| now.saturating_duration_since(prev) >= MOUSE_TRAVEL_DECAY_WINDOW)
            {
                self.mouse_travel = 0;
            }
            self.last_mouse_move = Some(now);
            self.mouse_travel = self.mouse_travel.saturating_add(value.saturating_abs());
            if self.mouse_travel >= MOUSE_YIELD_THRESHOLD {
                return Some(InterruptReason::HumanMouse);
            }
        }
        None
    }
}

/// RAII passive monitor over physical input devices during a batch.
pub(crate) struct HumanInterruptGuard {
    stop: Arc<AtomicBool>,
    reason: Arc<AtomicU8>,
    thread: Option<JoinHandle<()>>,
}

impl HumanInterruptGuard {
    pub(crate) fn start(yield_on_human_input: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let reason = Arc::new(AtomicU8::new(0));
        if cfg!(test) {
            return Self {
                stop,
                reason,
                thread: None,
            };
        }
        let devices = open_physical_devices();
        if devices.is_empty() {
            return Self {
                stop,
                reason,
                thread: None,
            };
        }
        let stop_t = Arc::clone(&stop);
        let reason_t = Arc::clone(&reason);
        let thread = thread::Builder::new()
            .name("human-interrupt".into())
            .spawn(move || watch_loop(devices, yield_on_human_input, &stop_t, &reason_t))
            .ok();
        Self {
            stop,
            reason,
            thread,
        }
    }

    pub(crate) fn interrupted(&self) -> Option<InterruptReason> {
        InterruptReason::from_u8(self.reason.load(Ordering::Acquire))
    }
}

impl Drop for HumanInterruptGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn open_physical_devices() -> Vec<Device> {
    let Ok(paths) = event_device_paths() else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for path in paths {
        let Ok(device) = Device::open(&path) else {
            continue;
        };
        let caps = device_caps(&path, &device);
        if classify(&caps).is_some() && device.set_nonblocking(true).is_ok() {
            devices.push(device);
        }
    }
    devices
}

fn watch_loop(
    mut devices: Vec<Device>,
    yield_on_human_input: bool,
    stop: &AtomicBool,
    reason: &AtomicU8,
) {
    let mut detector = InterruptDetector::new(yield_on_human_input);
    let mut pollfds: Vec<libc::pollfd> = devices
        .iter()
        .map(|d| libc::pollfd {
            fd: d.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();

    while !stop.load(Ordering::Acquire) && !devices.is_empty() {
        for pfd in &mut pollfds {
            pfd.revents = 0;
        }
        // SAFETY: pollfds points to a valid slice for the duration of the call.
        let ready = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                POLL_INTERVAL_MS,
            )
        };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            continue;
        }
        let now = Instant::now();
        let mut faulted = Vec::new();
        for (i, device) in devices.iter_mut().enumerate() {
            let revents = pollfds[i].revents;
            let mut drop_device = revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
            if revents & libc::POLLIN != 0 {
                match device.fetch_events() {
                    Ok(events) => {
                        for ev in events {
                            if let Some(hit) =
                                detector.feed(ev.event_type().0, ev.code(), ev.value(), now)
                            {
                                reason.store(hit as u8, Ordering::Release);
                                return;
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => {
                        drop_device = true;
                    }
                }
            }
            if drop_device {
                faulted.push(i);
            }
        }
        for idx in faulted.into_iter().rev() {
            let dev = devices.swap_remove(idx);
            pollfds.swap_remove(idx);
            eprintln!(
                "computer-use-linux: dropping disconnected human-interrupt input device {:?}",
                dev.name().unwrap_or("unknown")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_esc_within_window_aborts_even_without_yield() {
        let mut det = InterruptDetector::new(false);
        let t0 = Instant::now();
        assert_eq!(det.feed(EV_KEY, KEY_ESC, 1, t0), None);
        assert_eq!(
            det.feed(EV_KEY, KEY_ESC, 0, t0 + Duration::from_millis(50)),
            None
        );
        assert_eq!(
            det.feed(EV_KEY, KEY_ESC, 1, t0 + Duration::from_millis(220)),
            Some(InterruptReason::EscapeDoubleTap)
        );
    }

    #[test]
    fn slow_esc_taps_do_not_false_trigger() {
        let mut det = InterruptDetector::new(false);
        let t0 = Instant::now();
        assert_eq!(det.feed(EV_KEY, KEY_ESC, 1, t0), None);
        assert_eq!(
            det.feed(EV_KEY, KEY_ESC, 1, t0 + Duration::from_millis(800)),
            None
        );
    }

    #[test]
    fn yield_mode_triggers_on_mouse_travel_or_keypress() {
        let mut det = InterruptDetector::new(true);
        let t0 = Instant::now();
        assert_eq!(det.feed(EV_REL, REL_X, 10, t0), None);
        assert_eq!(
            det.feed(EV_REL, REL_Y, -16, t0 + Duration::from_millis(10)),
            Some(InterruptReason::HumanMouse)
        );

        let mut det2 = InterruptDetector::new(true);
        assert_eq!(
            det2.feed(EV_KEY, KeyCode::KEY_A.0, 1, t0),
            Some(InterruptReason::HumanKeyboard)
        );
    }

    #[test]
    fn mouse_travel_decays_after_idle_window_preventing_jitter_yield() {
        let mut det = InterruptDetector::new(true);
        let mut t = Instant::now();
        for _ in 0..10 {
            assert_eq!(det.feed(EV_REL, REL_X, 5, t), None);
            t += Duration::from_millis(300);
        }
        // Continuous movement within the decay window still triggers immediately.
        assert_eq!(det.feed(EV_REL, REL_X, 15, t), None);
        assert_eq!(
            det.feed(EV_REL, REL_Y, -10, t + Duration::from_millis(20)),
            Some(InterruptReason::HumanMouse)
        );
    }
}
