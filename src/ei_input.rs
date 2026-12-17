//! A portal-owned EIS connection. Input starts only after the requested devices
//! have resumed, rather than treating the transport handshake as device readiness.
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reis::{
    ei,
    event::{Device, DeviceCapability, EiEvent},
};
use std::{os::unix::net::UnixStream, time::Duration};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy)]
pub(crate) enum DeviceKind {
    Keyboard,
    Pointer,
}

#[derive(Clone, Copy)]
pub(crate) enum Input {
    Keysym(i32, u32),
    Keycode(i32, u32),
    Motion(f64, f64),
    Button(i32, u32),
    Scroll(u32, i32),
}

impl Input {
    fn is_release(self) -> bool {
        matches!(
            self,
            Input::Keysym(_, 0) | Input::Keycode(_, 0) | Input::Button(_, 0)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldInput {
    Keysym(i32),
    Keycode(i32),
    Button(i32),
}

impl HeldInput {
    fn release_input(self) -> Input {
        match self {
            Self::Keysym(key) => Input::Keysym(key, 0),
            Self::Keycode(key) => Input::Keycode(key, 0),
            Self::Button(button) => Input::Button(button, 0),
        }
    }
}

#[derive(Default)]
struct HeldInputs {
    held: Vec<HeldInput>,
}

impl HeldInputs {
    fn record(&mut self, input: Input) {
        match input {
            Input::Keysym(key, state) => self.set(HeldInput::Keysym(key), state != 0),
            Input::Keycode(key, state) => self.set(HeldInput::Keycode(key), state != 0),
            Input::Button(button, state) => self.set(HeldInput::Button(button), state != 0),
            Input::Motion(..) | Input::Scroll(..) => {}
        }
    }

    fn set(&mut self, item: HeldInput, pressed: bool) {
        if pressed {
            if !self.held.contains(&item) {
                self.held.push(item);
            }
        } else {
            self.held.retain(|existing| *existing != item);
        }
    }

    fn drain_releases(&mut self) -> Vec<Input> {
        self.held
            .drain(..)
            .rev()
            .map(HeldInput::release_input)
            .collect()
    }
}

struct WorkerState {
    connection: reis::event::Connection,
    devices: Vec<InputDevice>,
    held: HeldInputs,
}

impl WorkerState {
    fn release_all(&mut self) {
        for release in self.held.drain_releases() {
            let _ = emit(release, &self.connection, &self.devices);
        }
    }
}

impl Drop for WorkerState {
    fn drop(&mut self) {
        self.release_all();
    }
}

struct InputDevice {
    device: Device,
    active: bool,
    sequence: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum EiSendError {
    /// Worker closed before this input was queued; nothing was sent.
    WorkerClosed,
    /// Recoverable per-input refusal before framing/flushing (e.g. paused device
    /// or motion point outside all device regions); nothing was sent and the
    /// worker remains alive.
    NotEmitted(String),
    /// Fatal transport/flush error; worker is exiting and delivery is unknown.
    TransportFailed(String),
    /// Timed out waiting to enqueue or receive acknowledgement; delivery is unknown.
    TimedOut(String),
}

impl EiSendError {
    pub(crate) fn is_not_sent(&self) -> bool {
        matches!(self, Self::WorkerClosed | Self::NotEmitted(_))
    }

    pub(crate) fn is_session_gone(&self) -> bool {
        matches!(self, Self::WorkerClosed | Self::TransportFailed(_))
    }
}

impl std::fmt::Display for EiSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkerClosed => f.write_str("EIS input connection closed"),
            Self::NotEmitted(msg) | Self::TransportFailed(msg) | Self::TimedOut(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for EiSendError {}

enum EmitError {
    Recoverable(String),
    Fatal(String),
}

enum ReleaseCommand {
    Input(Input, Receipt),
    ReleaseAll,
}

type Receipt = oneshot::Sender<std::result::Result<(), EiSendError>>;
#[derive(Clone)]
pub(crate) struct EiInput {
    sender: mpsc::Sender<(Input, Receipt)>,
    release_sender: mpsc::UnboundedSender<ReleaseCommand>,
}

impl EiInput {
    pub(crate) fn is_alive(&self) -> bool {
        !self.sender.is_closed() && !self.release_sender.is_closed()
    }

    pub(crate) async fn connect(stream: UnixStream, kind: DeviceKind) -> Result<Self> {
        // reis's event stream is !Send. Give each granted session a private
        // thread; dropping every sender closes its channel and ends the thread.
        let (sender, receiver) = mpsc::channel(1);
        let (release_sender, release_receiver) = mpsc::unbounded_channel();
        let (ready, started) = oneshot::channel();
        std::thread::Builder::new()
            .name("cul-eis-input".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(worker(stream, kind, receiver, release_receiver, ready));
            })
            .context("could not start EIS input worker")?;
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .context("EIS devices did not resume before the input startup deadline")?
            .context("EIS worker ended before device readiness")?
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            sender,
            release_sender,
        })
    }

    pub(crate) async fn send(&self, input: Input) -> Result<()> {
        let (receipt, received) = oneshot::channel();
        if input.is_release() {
            // Queue releases on an unbounded channel so a release can never time
            // out waiting to enter a full bounded channel and leave a key/button stuck.
            if self
                .release_sender
                .send(ReleaseCommand::Input(input, receipt))
                .is_err()
            {
                return Err(anyhow::Error::new(EiSendError::WorkerClosed));
            }
            return match tokio::time::timeout(Duration::from_secs(3), received).await {
                Ok(Ok(Ok(()))) => Ok(()),
                Ok(Ok(Err(error))) => Err(anyhow::Error::new(error)),
                Ok(Err(_)) => Err(anyhow::Error::new(EiSendError::TransportFailed(
                    "EIS input worker stopped".into(),
                ))),
                Err(_) => {
                    let _ = self.release_sender.send(ReleaseCommand::ReleaseAll);
                    Err(anyhow::Error::new(EiSendError::TimedOut(
                        "EIS input dispatch timed out; re-observe before retrying".into(),
                    )))
                }
            };
        }
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            if self.sender.send((input, receipt)).await.is_err() {
                return Err(EiSendError::WorkerClosed);
            }
            match received.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(EiSendError::TransportFailed(
                    "EIS input worker stopped".into(),
                )),
            }
        })
        .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(anyhow::Error::new(error)),
            Err(_) => {
                let _ = self.release_sender.send(ReleaseCommand::ReleaseAll);
                Err(anyhow::Error::new(EiSendError::TimedOut(
                    "EIS input dispatch timed out; re-observe before retrying".into(),
                )))
            }
        }
    }
}

fn dispatch_worker_input(
    input: Input,
    receipt: Receipt,
    state: &mut WorkerState,
) -> bool {
    match emit(input, &state.connection, &state.devices) {
        Ok(()) => {
            state.held.record(input);
            let _ = receipt.send(Ok(()));
            true
        }
        Err(EmitError::Recoverable(message)) => {
            let _ = receipt.send(Err(EiSendError::NotEmitted(message)));
            // Keep the worker alive on recoverable per-input errors (e.g. paused
            // device during screen lock or out-of-region motion point).
            true
        }
        Err(EmitError::Fatal(message)) => {
            let _ = receipt.send(Err(EiSendError::TransportFailed(message)));
            false
        }
    }
}

async fn worker(
    stream: UnixStream,
    kind: DeviceKind,
    mut requests: mpsc::Receiver<(Input, Receipt)>,
    mut releases: mpsc::UnboundedReceiver<ReleaseCommand>,
    ready: oneshot::Sender<std::result::Result<(), String>>,
) {
    let startup = async {
        let context = ei::Context::new(stream)?;
        let (connection, mut events) = context
            .handshake_tokio("computer-use-linux", ei::handshake::ContextType::Sender)
            .await
            .map_err(|error| anyhow!("EIS handshake failed: {error}"))?;
        let mut devices = Vec::new();
        loop {
            let event = events
                .next()
                .await
                .context("EIS ended before devices resumed")??;
            handle_event(event, kind, &connection, &mut devices)?;
            if device_ready(kind, &devices) {
                break;
            }
        }
        Ok::<_, anyhow::Error>((connection, events, devices))
    };
    let (connection, mut events, devices) =
        match tokio::time::timeout(Duration::from_secs(5), startup).await {
            Ok(Ok(state)) => state,
            Ok(Err(error)) => {
                let _ = ready.send(Err(format!("{error:#}")));
                return;
            }
            Err(_) => {
                let _ = ready.send(Err("EIS device readiness timed out".into()));
                return;
            }
        };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut state = WorkerState {
        connection,
        devices,
        held: HeldInputs::default(),
    };
    loop {
        tokio::select! {
            biased;
            event = events.next() => {
                let Some(Ok(event)) = event else { break };
                if handle_event(event, kind, &state.connection, &mut state.devices).is_err() { break; }
            }
            release = releases.recv() => {
                match release {
                    Some(ReleaseCommand::Input(input, receipt)) => {
                        if !dispatch_worker_input(input, receipt, &mut state) {
                            break;
                        }
                    }
                    Some(ReleaseCommand::ReleaseAll) => {
                        state.release_all();
                    }
                    None => break,
                }
            }
            request = requests.recv() => {
                let Some((input, receipt)) = request else {
                    while let Ok(cmd) = releases.try_recv() {
                        match cmd {
                            ReleaseCommand::Input(input, receipt) => {
                                if !dispatch_worker_input(input, receipt, &mut state) {
                                    break;
                                }
                            }
                            ReleaseCommand::ReleaseAll => state.release_all(),
                        }
                    }
                    break;
                };
                // A caller that timed out must not leave queued presses behind,
                // but releases must always run so keys/buttons never stick down.
                if receipt.is_closed() && !input.is_release() { continue; }
                if !dispatch_worker_input(input, receipt, &mut state) {
                    break;
                }
            }
        }
    }
    state.release_all();
}

fn handle_event(
    event: EiEvent,
    kind: DeviceKind,
    connection: &reis::event::Connection,
    devices: &mut Vec<InputDevice>,
) -> Result<()> {
    match event {
        EiEvent::Disconnected(event) => bail!(
            "EIS input disconnected: {:?} {:?}",
            event.reason,
            event.explanation
        ),
        EiEvent::SeatRemoved(_) => bail!("EIS input seat was removed"),
        EiEvent::SeatAdded(event) => {
            let capabilities = match kind {
                DeviceKind::Keyboard => DeviceCapability::Keyboard | DeviceCapability::Text,
                DeviceKind::Pointer => {
                    DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                }
            };
            event.seat.bind_capabilities(capabilities);
        }
        EiEvent::DeviceAdded(event) => {
            if event.device.device().version() >= 3 {
                event.device.device().ready();
            }
            devices.push(InputDevice {
                device: event.device,
                active: false,
                sequence: 0,
            });
        }
        EiEvent::DeviceResumed(event) => {
            if let Some(state) = devices
                .iter_mut()
                .find(|state| state.device == event.device)
            {
                event
                    .device
                    .device()
                    .start_emulating(event.serial, state.sequence);
                state.sequence = state.sequence.wrapping_add(1);
                state.active = true;
            }
        }
        EiEvent::DevicePaused(event) => {
            if let Some(state) = devices
                .iter_mut()
                .find(|state| state.device == event.device)
            {
                state.active = false;
            }
        }
        EiEvent::DeviceRemoved(event) => {
            devices.retain(|state| state.device != event.device);
        }
        _ => {}
    }
    connection
        .flush()
        .context("could not flush EIS device negotiation")?;
    Ok(())
}

fn device_ready(kind: DeviceKind, devices: &[InputDevice]) -> bool {
    let available = |name: &str| {
        devices.iter().any(|state| {
            let device = &state.device;
            state.active
                && match name {
                    "text" => device.interface::<ei::Text>().is_some(),
                    "keyboard" => device.interface::<ei::Keyboard>().is_some(),
                    "pointer" => device.interface::<ei::PointerAbsolute>().is_some(),
                    "button" => device.interface::<ei::Button>().is_some(),
                    "scroll" => device.interface::<ei::Scroll>().is_some(),
                    _ => false,
                }
        })
    };
    match kind {
        DeviceKind::Keyboard => available("text") && available("keyboard"),
        DeviceKind::Pointer => available("pointer") && available("button") && available("scroll"),
    }
}

fn emit(
    input: Input,
    connection: &reis::event::Connection,
    devices: &[InputDevice],
) -> std::result::Result<(), EmitError> {
    let key_state = |state| {
        if state == 0 {
            ei::keyboard::KeyState::Released
        } else {
            ei::keyboard::KeyState::Press
        }
    };
    let mut emitted = false;
    for state in devices {
        let device = &state.device;
        if !state.active {
            continue;
        }
        if let Input::Motion(x, y) = input {
            if !device.regions().iter().any(|region| {
                x >= region.x as f64
                    && y >= region.y as f64
                    && x < region.x as f64 + region.width as f64
                    && y < region.y as f64 + region.height as f64
            }) {
                continue;
            }
        }
        match input {
            Input::Keysym(key, state) => {
                if let Some(interface) = device.interface::<ei::Text>() {
                    interface.keysym(key as u32, key_state(state));
                }
            }
            Input::Keycode(key, state) => {
                if let Some(interface) = device.interface::<ei::Keyboard>() {
                    interface.key(key as u32, key_state(state));
                }
            }
            Input::Motion(x, y) => {
                if let Some(interface) = device.interface::<ei::PointerAbsolute>() {
                    interface.motion_absolute(x as f32, y as f32);
                }
            }
            Input::Button(button, state) => {
                if let Some(interface) = device.interface::<ei::Button>() {
                    interface.button(
                        button as u32,
                        if state == 0 {
                            ei::button::ButtonState::Released
                        } else {
                            ei::button::ButtonState::Press
                        },
                    );
                }
            }
            Input::Scroll(axis, steps) => {
                if let Some(interface) = device.interface::<ei::Scroll>() {
                    let value = steps.saturating_mul(120);
                    interface.scroll_discrete(
                        if axis == 1 { value } else { 0 },
                        if axis == 0 { value } else { 0 },
                    );
                }
            }
        }
        // A device can carry only some requested interfaces. Do not frame a
        // different device or claim success when that interface was paused.
        let has_interface = match input {
            Input::Keysym(..) => device.interface::<ei::Text>().is_some(),
            Input::Keycode(..) => device.interface::<ei::Keyboard>().is_some(),
            Input::Motion(..) => device.interface::<ei::PointerAbsolute>().is_some(),
            Input::Button(..) => device.interface::<ei::Button>().is_some(),
            Input::Scroll(..) => device.interface::<ei::Scroll>().is_some(),
        };
        if has_interface {
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: now points to an initialized, writable timespec.
            if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
                return Err(EmitError::Recoverable(
                    "could not timestamp EIS input".to_string(),
                ));
            }
            let micros = (now.tv_sec as u64).saturating_mul(1_000_000) + now.tv_nsec as u64 / 1000;
            device.device().frame(connection.serial(), micros);
            emitted = true;
            break;
        }
    }
    if !emitted {
        return Err(EmitError::Recoverable(
            "EIS input device is not resumed; no input was sent".to_string(),
        ));
    }
    connection
        .flush()
        .map_err(|error| EmitError::Fatal(format!("could not flush EIS input: {error}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reis::{
        eis,
        handshake::EisHandshaker,
        request::{EisRequest, EisRequestConverter},
        PendingRequestResult,
    };
    use std::{os::fd::AsRawFd, time::Instant};

    fn next(context: &eis::Context) -> eis::Request {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(request) = context.pending_request() {
                return match request {
                    PendingRequestResult::Request(request) => request,
                    other => panic!("invalid EIS request: {other:?}"),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "EIS peer timed out");
            let mut fd = libc::pollfd {
                fd: context.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd points to a valid, writable pollfd for this socket.
            let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) };
            assert!(ready > 0, "EIS peer did not receive a request");
            context.read().unwrap();
        }
    }

    #[tokio::test]
    async fn first_key_waits_for_v3_ready_and_device_resumption() {
        let (client, server) = UnixStream::pair().unwrap();
        let (advertised, ready_seen) = oneshot::channel();
        let (resume, permitted) = std::sync::mpsc::channel();
        let (recorded, received) = oneshot::channel();
        let (finish, finished) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let context = eis::Context::new(server).unwrap();
            let mut handshake = EisHandshaker::new(&context, 1);
            let response = loop {
                if let Some(response) = handshake.handle_request(next(&context)).unwrap() {
                    break response;
                }
                context.flush().unwrap();
            };
            let mut converter = EisRequestConverter::new(&context, response, 1);
            let connection = converter.handle().clone();
            let _seat = connection.add_seat(
                Some("fixture"),
                DeviceCapability::Keyboard | DeviceCapability::Text,
            );
            connection.flush().unwrap();
            let mut advertised = Some(advertised);
            let mut keys = Vec::new();
            loop {
                converter.handle_request(next(&context)).unwrap();
                while let Some(request) = converter.next_request() {
                    match request {
                        EisRequest::Bind(request) => {
                            // A v3 peer must see ready before it can resume the device.
                            let device = request.seat.add_device(
                                Some("keyboard"),
                                eis::device::DeviceType::Virtual,
                                DeviceCapability::Keyboard | DeviceCapability::Text,
                                |_| {},
                            );
                            assert_eq!(device.device().version(), 3);
                            connection.flush().unwrap();
                        }
                        EisRequest::Ready(request) => {
                            advertised.take().unwrap().send(()).unwrap();
                            permitted.recv_timeout(Duration::from_secs(2)).unwrap();
                            request.device.resumed();
                            connection.flush().unwrap();
                        }
                        EisRequest::TextKeysym(request) => {
                            if request.state == eis::keyboard::KeyState::Press {
                                keys.push(request.keysym);
                            }
                            if keys.len() == 6 {
                                connection.connection().disconnected(
                                    connection.last_serial(),
                                    eis::connection::DisconnectReason::Disconnected,
                                    None,
                                );
                                connection.flush().unwrap();
                                recorded.send(keys).unwrap();
                                // Keep the socket alive. A terminal protocol event,
                                // rather than EOF, must stop the input worker.
                                finished.recv_timeout(Duration::from_secs(3)).unwrap();
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                connection.flush().unwrap();
            }
        });
        let connecting = EiInput::connect(client, DeviceKind::Keyboard);
        tokio::pin!(connecting);
        tokio::select! {
            _ = &mut connecting => panic!("transport handshake was mistaken for device readiness"),
            result = ready_seen => result.unwrap(),
        }
        resume.send(()).unwrap();
        let input = connecting.await.unwrap();
        for key in b"CUL312" {
            input.send(Input::Keysym(i32::from(*key), 1)).await.unwrap();
            // The peer may close after the last press; every preceding key must
            // still have its matching release before the next one is sent.
            if *key != b'2' {
                input.send(Input::Keysym(i32::from(*key), 0)).await.unwrap();
            }
        }
        assert_eq!(
            received.await.unwrap(),
            b"CUL312"
                .iter()
                .map(|value| u32::from(*value))
                .collect::<Vec<_>>()
        );
        tokio::time::timeout(Duration::from_secs(3), input.sender.closed())
            .await
            .unwrap();
        assert!(input.send(Input::Keysym(i32::from(b'x'), 1)).await.is_err());
        finish.send(()).unwrap();
        peer.join().unwrap();
    }

    #[tokio::test]
    async fn closed_receipt_executes_release_skips_press_and_drop_releases_held() {
        let (client, server) = UnixStream::pair().unwrap();
        let (recorded, received) = oneshot::channel();
        let peer = std::thread::spawn(move || {
            let context = eis::Context::new(server).unwrap();
            let mut handshake = EisHandshaker::new(&context, 1);
            let response = loop {
                if let Some(response) = handshake.handle_request(next(&context)).unwrap() {
                    break response;
                }
                context.flush().unwrap();
            };
            let mut converter = EisRequestConverter::new(&context, response, 1);
            let connection = converter.handle().clone();
            let _seat = connection.add_seat(
                Some("fixture"),
                DeviceCapability::Keyboard | DeviceCapability::Text,
            );
            connection.flush().unwrap();
            let mut seen: Vec<(u32, bool)> = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut fd = libc::pollfd {
                    fd: context.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ready = unsafe { libc::poll(&mut fd, 1, rem.as_millis() as i32) };
                if ready <= 0 {
                    break;
                }
                match context.read() {
                    Ok(_) => {}
                    Err(_) => break,
                }
                while let Some(pending) = context.pending_request() {
                    match pending {
                        PendingRequestResult::Request(req) => {
                            converter.handle_request(req).unwrap();
                        }
                        _ => break,
                    }
                }
                while let Some(request) = converter.next_request() {
                    match request {
                        EisRequest::Bind(request) => {
                            let _device = request.seat.add_device(
                                Some("keyboard"),
                                eis::device::DeviceType::Virtual,
                                DeviceCapability::Keyboard | DeviceCapability::Text,
                                |_| {},
                            );
                            connection.flush().unwrap();
                        }
                        EisRequest::Ready(request) => {
                            request.device.resumed();
                            connection.flush().unwrap();
                        }
                        EisRequest::TextKeysym(request) => {
                            let pressed = request.state == eis::keyboard::KeyState::Press;
                            seen.push((request.keysym, pressed));
                        }
                        _ => {}
                    }
                }
                connection.flush().unwrap();
                if fd.revents & libc::POLLHUP != 0 {
                    break;
                }
            }
            let _ = recorded.send(seen);
        });

        let input = EiInput::connect(client, DeviceKind::Keyboard)
            .await
            .unwrap();
        // Press 'a' normally.
        input.send(Input::Keysym(i32::from(b'a'), 1)).await.unwrap();
        // Enqueue a press for 'b' whose caller already dropped/timed out -> must be skipped.
        let (closed_press_tx, closed_press_rx) = oneshot::channel();
        drop(closed_press_rx);
        input
            .sender
            .send((Input::Keysym(i32::from(b'b'), 1), closed_press_tx))
            .await
            .unwrap();
        // Enqueue a release for 'a' whose caller already dropped/timed out -> MUST still execute.
        let (closed_rel_tx, closed_rel_rx) = oneshot::channel();
        drop(closed_rel_rx);
        input
            .sender
            .send((Input::Keysym(i32::from(b'a'), 0), closed_rel_tx))
            .await
            .unwrap();
        // Press 'c' and 'd' without releasing them, then drop `input` -> worker must release both on exit.
        input.send(Input::Keysym(i32::from(b'c'), 1)).await.unwrap();
        input.send(Input::Keysym(i32::from(b'd'), 1)).await.unwrap();
        drop(input);

        let seen = tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        peer.join().unwrap();

        assert_eq!(
            seen,
            vec![
                (u32::from(b'a'), true),
                (u32::from(b'a'), false),
                (u32::from(b'c'), true),
                (u32::from(b'd'), true),
                (u32::from(b'd'), false),
                (u32::from(b'c'), false),
            ]
        );
    }

    #[tokio::test]
    async fn recoverable_emit_error_keeps_worker_alive_and_accepts_subsequent_input() {
        let (client, server) = UnixStream::pair().unwrap();
        let (pause_tx, pause_rx) = std::sync::mpsc::channel::<bool>();
        let (paused_ack_tx, paused_ack_rx) = oneshot::channel::<()>();
        let (resumed_ack_tx, resumed_ack_rx) = oneshot::channel::<()>();
        let (recorded, received) = oneshot::channel();
        let peer = std::thread::spawn(move || {
            let context = eis::Context::new(server).unwrap();
            let mut handshake = EisHandshaker::new(&context, 1);
            let response = loop {
                if let Some(response) = handshake.handle_request(next(&context)).unwrap() {
                    break response;
                }
                context.flush().unwrap();
            };
            let mut converter = EisRequestConverter::new(&context, response, 1);
            let connection = converter.handle().clone();
            let _seat = connection.add_seat(
                Some("fixture"),
                DeviceCapability::Keyboard | DeviceCapability::Text,
            );
            connection.flush().unwrap();
            let mut device_handle: Option<reis::request::Device> = None;
            let mut paused_ack = Some(paused_ack_tx);
            let mut resumed_ack = Some(resumed_ack_tx);
            let mut keys = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                while let Ok(should_pause) = pause_rx.try_recv() {
                    if let Some(ref dev) = device_handle {
                        if should_pause {
                            dev.paused();
                            connection.flush().unwrap();
                            if let Some(tx) = paused_ack.take() {
                                let _ = tx.send(());
                            }
                        } else {
                            dev.resumed();
                            connection.flush().unwrap();
                            if let Some(tx) = resumed_ack.take() {
                                let _ = tx.send(());
                            }
                        }
                    }
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let mut fd = libc::pollfd {
                    fd: context.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut fd, 1, 10) };
                if ready > 0 {
                    if context.read().is_err() {
                        break;
                    }
                    while let Some(pending) = context.pending_request() {
                        match pending {
                            PendingRequestResult::Request(req) => {
                                converter.handle_request(req).unwrap();
                            }
                            _ => break,
                        }
                    }
                    while let Some(request) = converter.next_request() {
                        match request {
                            EisRequest::Bind(request) => {
                                let dev = request.seat.add_device(
                                    Some("keyboard"),
                                    eis::device::DeviceType::Virtual,
                                    DeviceCapability::Keyboard | DeviceCapability::Text,
                                    |_| {},
                                );
                                device_handle = Some(dev);
                                connection.flush().unwrap();
                            }
                            EisRequest::Ready(request) => {
                                request.device.resumed();
                                connection.flush().unwrap();
                            }
                            EisRequest::TextKeysym(request) => {
                                if request.state == eis::keyboard::KeyState::Press {
                                    keys.push(request.keysym);
                                }
                            }
                            _ => {}
                        }
                    }
                    connection.flush().unwrap();
                    if fd.revents & libc::POLLHUP != 0 {
                        break;
                    }
                }
            }
            let _ = recorded.send(keys);
        });

        let input = EiInput::connect(client, DeviceKind::Keyboard)
            .await
            .unwrap();
        assert!(input.is_alive());

        // Pause device -> sending input must fail recoverably without killing worker.
        pause_tx.send(true).unwrap();
        paused_ack_rx.await.unwrap();
        // Give worker event loop a moment to process DevicePaused.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let err = input
            .send(Input::Keysym(i32::from(b'p'), 1))
            .await
            .expect_err("paused device must reject input");
        assert!(
            matches!(err.downcast_ref::<EiSendError>(), Some(EiSendError::NotEmitted(_))),
            "expected NotEmitted, got: {err:#}"
        );
        assert!(
            input.is_alive(),
            "recoverable emit error must keep EIS worker alive"
        );

        // Resume device -> subsequent input must succeed on the same worker!
        pause_tx.send(false).unwrap();
        resumed_ack_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        input.send(Input::Keysym(i32::from(b'k'), 1)).await.unwrap();
        input.send(Input::Keysym(i32::from(b'k'), 0)).await.unwrap();
        drop(input);

        let keys = tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        peer.join().unwrap();
        assert_eq!(keys, vec![u32::from(b'k')]);
    }
}
