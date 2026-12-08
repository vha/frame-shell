//! The frame shell's PC host services, linked into WiVRn's server through frame_abi.h: monitor capture and
//! encoding, browser media and wayvr-ipc clients, Music volume, running games, runtime metrics, system stats and
//! notifications, for one headset connection at a time.

mod capture;
mod clients;
mod compositor;
mod games;
mod ipc_proxy;
mod metrics;
mod metrics_proto;
mod notifications;
mod notify;
mod virtual_panels;
mod wayland_capture;

use frame_abi::{frame_host, frame_host_callbacks, frame_host_surface};
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    sync::{
        Arc, Mutex, MutexGuard, RwLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use wayvr_ipc::frame::{CaptureStatus, DesktopSettings, HostMessage, MonitorStatus, ShellMessage};

/// The server's callbacks, callable from any thread until frame_host_stop returns
struct Callbacks(frame_host_callbacks);
unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

/// What the workers send to the server; nothing goes out once stopping
#[derive(Clone)]
pub struct Output {
    callbacks: Arc<Callbacks>,
    stop: Arc<AtomicBool>,
    /// Held while calling back; stopping takes it to close it, so no callback runs after frame_host_stop
    open: Arc<RwLock<bool>>,
}

impl Output {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Sleeps for `duration` unless stopped first; false once stopped
    pub fn sleep(&self, duration: Duration) -> bool {
        let end = Instant::now() + duration;
        while !self.stopped() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
        false
    }

    /// Calls back into the server unless stopping
    fn call(&self, call: impl FnOnce(&frame_host_callbacks)) {
        let open = self
            .open
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *open {
            call(&self.callbacks.0);
        }
    }

    pub fn send(&self, message: &HostMessage) {
        let data = message.encode();
        self.call(|c| {
            if let Some(callback) = c.message {
                unsafe { callback(c.user, data.as_ptr(), data.len()) };
            }
        });
    }

    pub fn surface(&self, id: u32, size: (u32, u32), region: [f32; 4], name: &str, hevc: bool) {
        let name = CString::new(name.replace('\0', "")).unwrap_or_default();
        let surface = frame_host_surface {
            id,
            width: size.0,
            height: size.1,
            region,
            name: name.as_ptr(),
            codec: u32::from(hevc),
        };
        self.call(|c| {
            if let Some(callback) = c.surface {
                unsafe { callback(c.user, &surface) };
            }
        });
    }

    pub fn surface_region(&self, id: u32, region: [f32; 4]) {
        self.call(|c| {
            if let Some(callback) = c.surface_region {
                unsafe { callback(c.user, id, region.as_ptr()) };
            }
        });
    }

    pub fn removed(&self, id: u32) {
        self.call(|c| {
            if let Some(callback) = c.surface_removed {
                unsafe { callback(c.user, id) };
            }
        });
    }

    pub fn video(&self, id: u32, data: &[u8]) {
        self.call(|c| {
            if let Some(callback) = c.video {
                unsafe { callback(c.user, id, data.as_ptr(), data.len()) };
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn from_callbacks(callbacks: frame_host_callbacks) -> Self {
        Self {
            callbacks: Arc::new(Callbacks(callbacks)),
            stop: Arc::default(),
            open: Arc::new(RwLock::new(true)),
        }
    }

    #[cfg(test)]
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// State the shell sets and the capture workers read
#[derive(Default)]
pub struct Shared {
    pub settings: Mutex<Option<DesktopSettings>>,
    pub visibility: Mutex<HashMap<u32, bool>>,
    /// Monitors whose next frame must be a keyframe
    pub keyframes: Mutex<HashSet<u32>>,
    virtual_capture_wakes: Mutex<HashMap<u32, Arc<wayland_capture::CaptureWake>>>,
    /// Last keyframe sent by each virtual capture worker.
    pub virtual_keyframe_sizes: Mutex<HashMap<u32, (u32, u32)>>,
    pub resizing_virtual_outputs: Mutex<HashSet<u32>>,
    pub virtual_resize_ack: AtomicBool,
    pub virtual_window_follow: AtomicBool,
    pub decoded_virtual_resize: Mutex<Option<(u32, u64)>>,
    pub capture: Mutex<CaptureStatus>,
    pub output_layout: Mutex<capture::OutputLayout>,
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    /// Changes the capture status and sends it if that changed it
    pub fn capture(&self, output: &Output, change: impl FnOnce(&mut CaptureStatus)) {
        let mut status = lock(&self.capture);
        let old = status.clone();
        change(&mut status);
        if *status != old {
            output.send(&HostMessage::Capture(status.clone()));
        }
    }

    pub fn monitor(&self, output: &Output, name: &str, monitor: MonitorStatus) {
        self.capture(output, |status| {
            match status.monitors.iter_mut().find(|(known, _)| known == name) {
                Some((_, old)) => *old = monitor,
                None => status.monitors.push((name.to_owned(), monitor)),
            }
        });
    }

    pub fn settings(&self) -> DesktopSettings {
        lock(&self.settings).unwrap_or(DesktopSettings {
            bitrate_per_1080p: 16000,
            hevc: false,
        })
    }

    fn set_settings(&self, settings: DesktopSettings) {
        let changed = lock(&self.settings).replace(settings) != Some(settings);
        if changed {
            self.wake_virtual_captures();
        }
    }

    pub fn set_visibility(&self, surface: u32, visible: bool) {
        let previous = lock(&self.visibility).insert(surface, visible).unwrap_or(true);
        if previous != visible {
            self.wake_virtual_capture(surface);
        }
    }

    pub fn request_keyframe(&self, surface: u32) {
        if lock(&self.keyframes).insert(surface) {
            self.wake_virtual_capture(surface);
        }
    }

    pub fn cancel_virtual_capture(&self, surface: u32, cancel: &AtomicBool) {
        cancel.store(true, Ordering::Release);
        self.wake_virtual_capture(surface);
    }

    fn wake_virtual_capture(&self, surface: u32) {
        let wake = lock(&self.virtual_capture_wakes).get(&surface).cloned();
        if let Some(wake) = wake {
            wake.notify();
        }
    }

    fn wake_virtual_captures(&self) {
        for wake in lock(&self.virtual_capture_wakes).values() {
            wake.notify();
        }
    }

    pub fn update_outputs(&self, output: &Output, outputs: Vec<capture::OutputGeometry>) {
        let mut layout = lock(&self.output_layout);
        for (id, region) in layout.update(outputs) {
            output.surface_region(id, region);
        }
    }

    pub fn register_stream(&self, id: u32, output_name: String) {
        lock(&self.output_layout).register_stream(id, output_name);
    }

    pub fn unregister_stream(&self, id: u32) {
        lock(&self.output_layout).unregister_stream(id);
    }

    pub fn region_for_output(&self, output_name: &str) -> Option<[f32; 4]> {
        lock(&self.output_layout).region_for_output(output_name)
    }

    /// Re-pushes the latest computed region while holding `output_layout`, eliminating races with concurrent layout updates.
    pub fn sync_surface_region(&self, output: &Output, id: u32) {
        let layout = lock(&self.output_layout);
        if let Some(region) = layout.region_for_stream(id) {
            output.surface_region(id, region);
        }
    }
}

struct Host {
    output: Output,
    identity: wayvr_ipc::frame::HostIdentity,
    shared: Arc<Shared>,
    games: Sender<games::Command>,
    focus: Sender<clients::Command>,
    proxy: Arc<ipc_proxy::Proxy>,
    virtuals: virtual_panels::VirtualManager,
    threads: Vec<JoinHandle<()>>,
}

impl Host {
    fn start(
        callbacks: frame_host_callbacks,
        identity: wayvr_ipc::frame::HostIdentity,
    ) -> anyhow::Result<Self> {
        gstreamer::init()?;
        wayvr_ipc::metrics::serve();
        let output = Output {
            callbacks: Arc::new(Callbacks(callbacks)),
            stop: Arc::default(),
            open: Arc::new(RwLock::new(true)),
        };
        output.send(&HostMessage::Identity(identity.clone()));
        let shared = Arc::new(Shared::default());
        let (games, games_rx) = mpsc::channel();
        let (focus, focus_rx) = mpsc::channel();
        let proxy = Arc::new(ipc_proxy::Proxy::default());
        // Run virtual manager startup & orphan sweep before `capture::run` enumerates physical monitors.
        let (virtuals, virtual_handle) =
            virtual_panels::VirtualManager::start(output.clone(), shared.clone());
        let mut threads = vec![virtual_handle];
        let mut spawn = |name: &str, body: Box<dyn FnOnce() + Send>| {
            threads.push(
                std::thread::Builder::new()
                    .name(format!("frame-{name}"))
                    .spawn(body)
                    .expect("spawning a host thread"),
            );
        };
        let worker = output.clone();
        spawn("games", Box::new(move || games::run(&worker, &games_rx)));
        let worker = output.clone();
        spawn("metrics", Box::new(move || metrics::run(&worker)));
        let worker = output.clone();
        spawn(
            "clients",
            Box::new(move || clients::run(&worker, &focus_rx)),
        );
        let worker = output.clone();
        spawn(
            "notify-udp",
            Box::new(move || notifications::run_udp(&worker)),
        );
        let worker = output.clone();
        spawn(
            "notify-dbus",
            Box::new(move || notifications::run_dbus(&worker)),
        );
        let (worker, connections) = (output.clone(), proxy.clone());
        spawn(
            "ipc",
            Box::new(move || ipc_proxy::run(&worker, &connections)),
        );
        let (worker, state) = (output.clone(), shared.clone());
        spawn("capture", Box::new(move || capture::run(&worker, &state)));
        Ok(Self {
            output,
            identity,
            shared,
            games,
            focus,
            proxy,
            virtuals,
            threads,
        })
    }

    fn receive(&self, message: ShellMessage) {
        match message {
            ShellMessage::DesktopSettings(settings) => {
                self.shared.set_settings(DesktopSettings {
                    bitrate_per_1080p: settings.bitrate_per_1080p.clamp(1000, 150000),
                    ..settings
                });
            }
            ShellMessage::DesktopVisibility { surface, visible } => {
                self.shared.set_visibility(surface, visible);
            }
            ShellMessage::StopGame { app_id, force } => {
                if app_id.parse::<u64>().is_ok() {
                    let _ = self.games.send(games::Command::Stop(app_id, force));
                }
            }
            ShellMessage::FocusClient(client) => {
                let _ = self.focus.send(clients::Command::Client(
                    client,
                    wayvr_ipc::frame::ClientAction::Select,
                ));
            }
            ShellMessage::ClientAction { client, action } => {
                let _ = self.focus.send(clients::Command::Client(client, action));
            }
            ShellMessage::RequestState => {
                self.output
                    .send(&HostMessage::Identity(self.identity.clone()));
                let capture = lock(&self.shared.capture).clone();
                self.output.send(&HostMessage::Capture(capture));
                self.virtuals.send(virtual_panels::Command::RequestState);
                let _ = self.focus.send(clients::Command::Refresh);
                let _ = self.games.send(games::Command::Refresh);
            }
            ShellMessage::BackgroundVisible(visible) => {
                let _ = self.focus.send(clients::Command::Background(visible));
            }
            ShellMessage::Ipc(connection, packet) => self.proxy.send(connection, &packet),
            ShellMessage::IpcClose(connection) => self.proxy.close(connection),
            ShellMessage::RefreshVirtualTargets => {
                self.virtuals.send(virtual_panels::Command::RefreshTargets);
            }
            ShellMessage::CreateVirtualPanel { source, size } => {
                self.virtuals
                    .send(virtual_panels::Command::Create { source, size });
            }
            ShellMessage::RestoreVirtualPanel(panel) => {
                self.virtuals.send(virtual_panels::Command::Restore(panel));
            }
            ShellMessage::CloseVirtualPanel { surface } => {
                self.virtuals
                    .send(virtual_panels::Command::Close { surface });
            }
            ShellMessage::FocusVirtualPanel { surface } => {
                self.virtuals
                    .send(virtual_panels::Command::Focus { surface });
            }
            ShellMessage::SetVirtualPanelSizing { surface, sizing } => {
                self.virtuals
                    .send(virtual_panels::Command::SetSizing { surface, sizing });
            }
            ShellMessage::SyncPanelLayout {
                placements,
                logical_sizes,
            } => {
                self.virtuals.send(virtual_panels::Command::SyncLayout {
                    placements,
                    logical_sizes,
                });
            }
            ShellMessage::EnableVirtualResizeAck => {
                self.shared
                    .virtual_resize_ack
                    .store(true, Ordering::Release);
            }
            ShellMessage::EnableVirtualWindowFollow => {
                self.shared.virtual_window_follow.store(true, Ordering::Release);
            }
            ShellMessage::VirtualDetach(gesture) => {
                self.virtuals.send(virtual_panels::Command::Detach(gesture));
            }
            ShellMessage::VirtualResizeDecoded { surface, serial } => {
                let mut ack = lock(&self.shared.decoded_virtual_resize);
                if ack.is_none_or(|(_, previous)| previous < serial) {
                    *ack = Some((surface, serial));
                }
            }
        }
    }

    fn stop(self) {
        self.output.stop.store(true, Ordering::Release);
        self.shared.wake_virtual_captures();
        self.virtuals.send(virtual_panels::Command::Shutdown);
        *self
            .output
            .open
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.proxy.close_all();
        for thread in self.threads {
            thread.join().expect("host worker panicked");
        }
    }
}

/// Checks the definitions below against frame_abi.h's declarations
const _: () = {
    let _: unsafe extern "C" fn(
        *const frame_host_callbacks,
        *const frame_abi::frame_host_identity,
    ) -> *mut frame_host = frame_abi::frame_host_start;
    let _: unsafe extern "C" fn(*mut frame_host, *const u8, usize) = frame_abi::frame_host_receive;
    let _: unsafe extern "C" fn(*mut frame_host, u32) = frame_abi::frame_host_request_keyframe;
    let _: unsafe extern "C" fn(*mut frame_host) = frame_abi::frame_host_stop;
};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_host_start(
    callbacks: *const frame_host_callbacks,
    identity: *const frame_abi::frame_host_identity,
) -> *mut frame_host {
    let Some(callbacks) = (unsafe { callbacks.as_ref() }).copied() else {
        return std::ptr::null_mut();
    };
    let identity = unsafe { identity.as_ref() }.expect("host identity");
    let text = |p| {
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    };
    let identity = wayvr_ipc::frame::HostIdentity {
        id: text(identity.id),
        name: text(identity.name),
        version: text(identity.version),
    };
    match std::panic::catch_unwind(|| Host::start(callbacks, identity)) {
        Ok(Ok(host)) => Box::into_raw(Box::new(host)).cast(),
        Ok(Err(error)) => {
            eprintln!("Frame host: {error:#}");
            std::ptr::null_mut()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_host_receive(host: *mut frame_host, data: *const u8, size: usize) {
    let Some(host) = (unsafe { host.cast::<Host>().as_ref() }) else {
        return;
    };
    if data.is_null() {
        return;
    }
    let data = unsafe { std::slice::from_raw_parts(data, size) };
    match ShellMessage::decode(data) {
        Ok(message) => {
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.receive(message)));
        }
        Err(error) => eprintln!("Frame host: invalid shell message: {error:#}"),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_host_request_keyframe(host: *mut frame_host, surface: u32) {
    if let Some(host) = unsafe { host.cast::<Host>().as_ref() } {
        host.shared.request_keyframe(surface);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn frame_host_stop(host: *mut frame_host) {
    if !host.is_null() {
        let host = unsafe { Box::from_raw(host.cast::<Host>()) };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.stop()));
    }
}
