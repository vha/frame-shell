//! The connected PCs' host services (the frame shell's desktop/, linked into WiVRn's server), reached through the
//! WiVRn client as wayvr_ipc::frame messages, one source number per PC. Received state waits here for the shell's
//! frame thread.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use wayvr_ipc::{
    frame::{
        CaptureStatus, DesktopSettings, HostMessage, Notification, RuntimeClient, SessionFrame,
        ShellMessage, VirtualPanelRestore, VirtualState, VirtualTargets,
    },
    packet_client::PacketClient,
    virtual_panel::DetachPlacement,
};

/// A wayvr-ipc client on a PC (source), tunnelled to the IPC server
pub enum IpcEvent {
    Open(u32, u32),
    Packet(u32, u32, PacketClient),
    Close(u32, u32),
    /// The PC went away, and its clients with it
    Disconnected(u32),
}

pub enum VirtualPanelEvent {
    RestoreFinished {
        source: u32,
        id: String,
        restored: Option<VirtualPanelRestore>,
    },
    Forgotten(String, String),
    Disconnected(u32),
}

/// One connected PC
struct Pc {
    games: Option<(Instant, Vec<String>)>,
    /// Its runtime's clients
    clients: Vec<RuntimeClient>,
    clients_known: bool,
    composition_supported: bool,
    sent_background: Option<bool>,
    sent_settings: Option<DesktopSettings>,
    capture: Option<CaptureStatus>,
    virtual_state: Option<Arc<VirtualState>>,
    virtual_targets: Option<VirtualTargets>,
    pending_resize_frames: BTreeMap<u32, ([u32; 2], u64)>,
    detach_preview: Option<DetachPlacement>,
    detached_panels: BTreeMap<u32, DetachPlacement>,
}

struct State {
    pcs: BTreeMap<u32, Pc>,
    /// What each PC should encode its monitors with, from its settings on the headset
    desktop_settings: BTreeMap<u32, DesktopSettings>,
    /// The VR PC's stats and runtime frame timings, for the watch
    frames: VecDeque<SessionFrame>,
    errors: VecDeque<String>,
    notifications: VecDeque<Notification>,
    virtual_reveals: Vec<(u32, u32)>,
    virtual_panel_events: Vec<VirtualPanelEvent>,
    window_moves: Vec<WindowMove>,
    ipc: VecDeque<IpcEvent>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pcs: BTreeMap::new(),
    desktop_settings: BTreeMap::new(),
    frames: VecDeque::new(),
    errors: VecDeque::new(),
    notifications: VecDeque::new(),
    virtual_reveals: Vec::new(),
    virtual_panel_events: Vec::new(),
    window_moves: Vec::new(),
    ipc: VecDeque::new(),
});

static VIRTUAL_HOST_REVISION: AtomicU64 = AtomicU64::new(0);

/// Host state older than this is gone with its PC
const FRESH: Duration = Duration::from_secs(3);

fn state() -> MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// False without that PC connected
pub fn send(source: u32, message: &ShellMessage) -> bool {
    state().pcs.contains_key(&source)
        && crate::frame_shell::send_host_message(source, &message.encode())
}

pub fn is_connected(source: u32) -> bool {
    state().pcs.contains_key(&source)
}

/// The connected PCs, and whether each streams VR
pub fn sources() -> Vec<(u32, bool)> {
    let background = crate::frame_hosts::background_source();
    state()
        .pcs
        .keys()
        .map(|&source| (source, Some(source) == background))
        .collect()
}

pub fn vr_source() -> Option<u32> {
    crate::frame_hosts::background_source().filter(|&source| is_connected(source))
}

pub fn background_changed() {
    state().frames.clear();
}

pub fn connected(source: u32, _background: bool) {
    let mut state = state();
    if state.pcs.contains_key(&source) {
        return;
    }
    state.pcs.insert(
        source,
        Pc {
            games: None,
            clients: Vec::new(),
            clients_known: false,
            composition_supported: false,
            sent_background: None,
            sent_settings: None,
            capture: None,
            virtual_state: None,
            virtual_targets: None,
            pending_resize_frames: BTreeMap::new(),
            detach_preview: None,
            detached_panels: BTreeMap::new(),
        },
    );
    drop(state);
    crate::frame_shell::send_host_message(source, &ShellMessage::RequestState.encode());
}

/// A message from a PC
pub fn receive(source: u32, data: &[u8]) {
    let message = match HostMessage::decode(data) {
        Ok(message) => message,
        Err(error) => {
            log::warn!("Invalid host message: {error:#}");
            return;
        }
    };
    let mut guard = state();
    let state = &mut *guard;
    let Some(pc) = state.pcs.get_mut(&source) else {
        return;
    };
    let vr = crate::frame_hosts::background_source() == Some(source);
    let mut enable_resize_ack = false;
    let mut enable_window_follow = false;
    match message {
        HostMessage::Games(games) => {
            let changed = pc.games.as_ref().is_none_or(|(_, old)| *old != games);
            pc.games = Some((Instant::now(), games));
            if changed {
                crate::frame_shell::bump_lobby_state();
            }
        }
        HostMessage::Identity(identity) => {
            if crate::frame_hosts::identity(source, identity) {
                VIRTUAL_HOST_REVISION.fetch_add(1, Ordering::Release);
                crate::frame_shell::mark_virtual_layout_dirty();
            }
            crate::frame_shell::bump_lobby_state();
        }
        HostMessage::CompositionSupported => {
            pc.composition_supported = true;
            crate::frame_shell::runtime_clients(source, &pc.clients, pc.clients_known, true);
        }
        HostMessage::RuntimeUnavailable => {
            if pc.clients_known {
                log::warn!("PC connection {source}: runtime state unavailable");
            }
            pc.clients_known = false;
            crate::frame_shell::runtime_clients(source, &[], false, pc.composition_supported);
            crate::frame_shell::bump_lobby_state();
        }
        HostMessage::Clients(clients) => {
            if !pc.clients_known {
                log::info!(
                    "PC connection {source}: runtime state available ({} XR clients)",
                    clients.len()
                );
            }
            crate::frame_shell::runtime_clients(source, &clients, true, pc.composition_supported);
            if !pc.clients_known || pc.clients != clients {
                pc.clients_known = true;
                pc.clients = clients;
                crate::frame_shell::bump_lobby_state();
            }
        }
        HostMessage::Frames(frames) => {
            if vr {
                state.frames.extend(frames);
                let excess = state.frames.len().saturating_sub(256);
                state.frames.drain(..excess);
            }
        }
        HostMessage::Error(error) => {
            if state.errors.len() < 8 {
                state.errors.push_back(error);
            }
        }
        HostMessage::Notification(notification) => {
            if state.notifications.len() < 16 {
                state.notifications.push_back(notification);
            }
        }
        HostMessage::IpcOpen(id) => state.ipc.push_back(IpcEvent::Open(source, id)),
        HostMessage::Ipc(id, packet) => {
            if state.ipc.len() < 1024 {
                state.ipc.push_back(IpcEvent::Packet(source, id, packet));
            }
        }
        HostMessage::IpcClose(id) => state.ipc.push_back(IpcEvent::Close(source, id)),
        HostMessage::Capture(capture) => pc.capture = Some(capture),
        HostMessage::VirtualState(virtual_state) => {
            enable_window_follow = virtual_state.capabilities.window_follow
                && !pc
                    .virtual_state
                    .as_ref()
                    .is_some_and(|old| old.capabilities.window_follow);
            enable_resize_ack = virtual_state.capabilities.resize_panel
                && !pc
                    .virtual_state
                    .as_ref()
                    .is_some_and(|prev| prev.capabilities.resize_panel);
            pc.pending_resize_frames
                .retain(|surface, _| virtual_state.panels.iter().any(|p| p.surface == *surface));
            if pc.virtual_state.as_deref() != Some(&virtual_state) {
                if pc.virtual_state.as_ref().is_none_or(|old| {
                    old.panels != virtual_state.panels
                        || old.physical_monitors != virtual_state.physical_monitors
                }) {
                    crate::frame_shell::mark_virtual_layout_dirty();
                }
                pc.virtual_state = Some(Arc::new(virtual_state));
                VIRTUAL_HOST_REVISION.fetch_add(1, Ordering::Release);
                crate::frame_shell::bump_lobby_state();
            }
        }
        HostMessage::RevealVirtualPanel(surface) => {
            if state.virtual_reveals.len() < 16 {
                state.virtual_reveals.push((source, surface));
            }
        }
        HostMessage::VirtualPanelRestoreFinished(id) => {
            // The host publishes the new panel in VirtualState before acknowledging a restore.
            let restored = pc.virtual_state.as_ref().and_then(|state| {
                state.panels.iter()
                    .filter_map(|panel| panel.restore.as_ref())
                    .find(|saved| saved.id == id)
                    .cloned()
            });
            state.virtual_panel_events.push(VirtualPanelEvent::RestoreFinished {
                source,
                id,
                restored,
            });
        }
        HostMessage::VirtualPanelForgotten(id) => {
            if let Some(pc) = crate::frame_hosts::identity_id(source) {
                state.virtual_panel_events.push(VirtualPanelEvent::Forgotten(pc, id));
            }
        }
        HostMessage::VirtualTargets(targets) => {
            if pc.virtual_targets.as_ref() != Some(&targets) {
                pc.virtual_targets = Some(targets);
                crate::frame_shell::bump_lobby_state();
            }
        }
        HostMessage::VerifyVirtualResize {
            surface,
            size,
            serial,
        } => {
            if pc
                .virtual_state
                .as_ref()
                .is_some_and(|state| state.panels.iter().any(|p| p.surface == surface))
            {
                pc.pending_resize_frames.insert(surface, (size, serial));
            }
        }
        HostMessage::VirtualWindowMoved {
            surface,
            delta,
            output_size,
        } => {
            if state.window_moves.len() < 32 {
                state.window_moves.push(WindowMove {
                    source,
                    surface,
                    delta,
                    output_size,
                });
            }
        }
        HostMessage::DetachPreview(preview) => {
            if pc.detach_preview.is_none() && preview.is_some() && state.errors.len() < 8 {
                state.errors.push_back("Drop to create panel".into());
            }
            pc.detach_preview = preview;
        }
        HostMessage::DetachedPanel { surface, placement } => {
            if pc.detached_panels.len() >= 8
                && let Some(first) = pc.detached_panels.keys().next().copied()
            {
                pc.detached_panels.remove(&first);
            }
            pc.detached_panels.insert(surface, placement);
        }
    }
    drop(guard);
    if enable_resize_ack {
        send(source, &ShellMessage::EnableVirtualResizeAck);
    }
    if enable_window_follow {
        send(source, &ShellMessage::EnableVirtualWindowFollow);
    }
    sync_presentation();
}

pub fn virtual_frame_rendered(source: u32, surface: u32, size: [u32; 2]) {
    let serial = {
        let mut state = state();
        let Some(pc) = state.pcs.get_mut(&source) else {
            return;
        };
        let Some((expected, serial)) = pc.pending_resize_frames.get(&surface).copied() else {
            return;
        };
        if expected != size {
            return;
        }
        pc.pending_resize_frames.remove(&surface);
        serial
    };
    send(
        source,
        &ShellMessage::VirtualResizeDecoded { surface, serial },
    );
}

pub fn composition_supported(source: u32) -> bool {
    state()
        .pcs
        .get(&source)
        .is_some_and(|pc| pc.composition_supported)
}

pub fn sync_presentation() {
    let background = crate::frame_hosts::background_source();
    let mut state = state();
    for (&source, pc) in &mut state.pcs {
        let visible = background == Some(source);
        if pc.composition_supported
            && pc.sent_background != Some(visible)
            && crate::frame_shell::send_host_message(
                source,
                &ShellMessage::BackgroundVisible(visible).encode(),
            )
        {
            pc.sent_background = Some(visible);
        }
    }
}

/// A PC's connection ended
pub fn disconnected(source: u32) {
    let was_background = crate::frame_hosts::background_source() == Some(source);
    crate::frame_hosts::disconnected(source);
    let mut state = state();
    state.desktop_settings.remove(&source);
    let Some(pc) = state.pcs.remove(&source) else {
        return;
    };
    if pc.virtual_state.is_some() {
        VIRTUAL_HOST_REVISION.fetch_add(1, Ordering::Release);
    }
    if was_background {
        state.frames.clear();
    }
    state.ipc.retain(|event| match event {
        IpcEvent::Open(from, _) | IpcEvent::Packet(from, _, _) | IpcEvent::Close(from, _) => {
            *from != source
        }
        IpcEvent::Disconnected(_) => true,
    });
    state.ipc.push_back(IpcEvent::Disconnected(source));
    state.virtual_panel_events.push(VirtualPanelEvent::Disconnected(source));
}

/// Sends a PC its desktop stream settings when they changed
pub fn sync_desktop_settings(source: u32, settings: DesktopSettings) {
    state().desktop_settings.insert(source, settings);
    resync_desktop_settings();
}

/// Sends PCs their desktop stream settings if they don't have them, e.g. a newly connected one
pub fn resync_desktop_settings() {
    let sources: Vec<(u32, DesktopSettings)> = {
        let state = state();
        state
            .pcs
            .iter()
            .filter_map(|(&source, pc)| {
                let settings = *state.desktop_settings.get(&source)?;
                (pc.sent_settings != Some(settings)).then_some((source, settings))
            })
            .collect()
    };
    for (source, settings) in sources {
        if send(source, &ShellMessage::DesktopSettings(settings))
            && let Some(pc) = state().pcs.get_mut(&source)
        {
            pc.sent_settings = Some(settings);
        }
    }
}

/// Where a connected PC's monitor capture stands, unknown until it says
pub fn capture(source: u32) -> Option<CaptureStatus> {
    state().pcs.get(&source).and_then(|pc| pc.capture.clone())
}

pub fn virtual_state(source: u32) -> Option<Arc<VirtualState>> {
    state()
        .pcs
        .get(&source)
        .and_then(|pc| pc.virtual_state.clone())
}

pub(crate) fn virtual_host_revision() -> u64 {
    VIRTUAL_HOST_REVISION.load(Ordering::Acquire)
}

pub(crate) fn virtual_states() -> Vec<(u32, Arc<VirtualState>)> {
    state()
        .pcs
        .iter()
        .filter_map(|(&source, pc)| Some((source, pc.virtual_state.clone()?)))
        .collect()
}

pub fn take_virtual_panel_events() -> Vec<VirtualPanelEvent> {
    std::mem::take(&mut state().virtual_panel_events)
}

pub fn virtual_targets(source: u32) -> Option<VirtualTargets> {
    state()
        .pcs
        .get(&source)
        .and_then(|pc| pc.virtual_targets.clone())
}

/// Steam app ids of a PC's running games
pub fn games(source: u32) -> Option<Vec<String>> {
    state()
        .pcs
        .get(&source)
        .and_then(|pc| pc.games.as_ref())
        .filter(|(updated, _)| updated.elapsed() < FRESH)
        .map(|(_, games)| games.clone())
}

/// A PC runtime's clients
pub fn clients(source: u32) -> Vec<RuntimeClient> {
    state()
        .pcs
        .get(&source)
        .filter(|pc| pc.clients_known)
        .map(|pc| pc.clients.clone())
        .unwrap_or_default()
}

pub fn error(message: String) {
    state().errors.push_back(message);
}

pub fn clients_known(source: u32) -> bool {
    state().pcs.get(&source).is_some_and(|pc| pc.clients_known)
}

/// Whether a games list went stale since the last call
pub fn games_expired() -> bool {
    let mut expired = false;
    for pc in state().pcs.values_mut() {
        if pc
            .games
            .as_ref()
            .is_some_and(|(updated, _)| updated.elapsed() >= FRESH)
        {
            pc.games = None;
            expired = true;
        }
    }
    expired
}

pub fn take_frames() -> Vec<SessionFrame> {
    state().frames.drain(..).collect()
}

pub fn take_errors() -> Vec<String> {
    state().errors.drain(..).collect()
}

pub fn take_virtual_reveals() -> Vec<(u32, u32)> {
    std::mem::take(&mut state().virtual_reveals)
}

pub struct WindowMove {
    pub source: u32,
    pub surface: u32,
    pub delta: [i32; 2],
    pub output_size: [u32; 2],
}

pub fn take_window_moves() -> Vec<WindowMove> {
    std::mem::take(&mut state().window_moves)
}

pub fn detach_preview() -> Option<(u32, DetachPlacement)> {
    state()
        .pcs
        .iter()
        .find_map(|(&source, pc)| pc.detach_preview.clone().map(|preview| (source, preview)))
}

pub fn take_detach_placement(source: u32, surface: u32) -> Option<DetachPlacement> {
    state()
        .pcs
        .get_mut(&source)?
        .detached_panels
        .remove(&surface)
}

pub fn take_notifications() -> Vec<Notification> {
    state().notifications.drain(..).collect()
}

pub fn take_ipc_events() -> Vec<IpcEvent> {
    state().ipc.drain(..).collect()
}

#[cfg(feature = "feat-monado-metrics")]
impl From<SessionFrame> for crate::subsystem::monado_metrics::proto::SessionFrame {
    fn from(f: SessionFrame) -> Self {
        Self {
            session_id: f.session_id,
            frame_id: f.frame_id,
            predicted_frame_time_ns: f.predicted_frame_time_ns,
            predicted_wake_up_time_ns: f.predicted_wake_up_time_ns,
            predicted_gpu_done_time_ns: f.predicted_gpu_done_time_ns,
            predicted_display_time_ns: f.predicted_display_time_ns,
            predicted_display_period_ns: f.predicted_display_period_ns,
            display_time_ns: f.display_time_ns,
            when_predicted_ns: f.when_predicted_ns,
            when_wait_woke_ns: f.when_wait_woke_ns,
            when_begin_ns: f.when_begin_ns,
            when_delivered_ns: f.when_delivered_ns,
            when_gpu_done_ns: f.when_gpu_done_ns,
            discarded: f.discarded,
            when_submit_begin_ns: f.when_submit_begin_ns,
            when_submit_end_ns: f.when_submit_end_ns,
            gpu_time_ns: f.gpu_time_ns,
        }
    }
}
