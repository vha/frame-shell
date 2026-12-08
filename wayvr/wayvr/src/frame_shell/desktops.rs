//! PC monitors: their overlays, frames and the input sent back

use super::*;
use std::{
    num::NonZeroU32,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) extern "C" fn desktop_surface(info: *const DesktopSurface) {
    let Some(info) = (unsafe { info.as_ref() }) else {
        return;
    };
    let key = surface_key(info.source, info.surface);
    if info.removed {
        if let Some(surface) = surfaces().remove(&key) {
            if let Some((frame, _)) = surface.frame {
                release_frame(frame.id);
            }
            if surface.virtual_panel {
                RETIRED_VIRTUALS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(surface.name);
                mark_virtual_layout_dirty();
            }
        }
        return;
    }
    let text = frame_abi::c_string::<64>;
    let connector = text(&info.name);
    if wayvr_ipc::frame::is_virtual_surface(info.surface) {
        let name = virtual_overlay_name(info.source, info.surface, &connector);
        log::info!("Virtual panel {name}: {}x{}", info.width, info.height);
        surfaces().entry(key).or_insert(Surface {
            visible: None,
            name,
            connector,
            registered: true,
            virtual_panel: true,
            initial_long_edge: NonZeroU32::new(info.width.max(info.height)),
            frame: None,
            spawned: 0,
        });
        mark_virtual_layout_dirty();
        return;
    }
    // Overlay names carry their saved layout, so name them after the PC and its monitor
    let name: Arc<str> = format!("{} {}", text(&info.source_name), connector)
        .trim()
        .into();
    log::info!("Desktop {name}: {}x{}", info.width, info.height);
    surfaces().entry(key).or_insert(Surface {
        visible: None,
        name,
        connector,
        registered: false,
        virtual_panel: false,
        initial_long_edge: None,
        frame: None,
        spawned: 0,
    });
}

pub(crate) extern "C" fn desktop_frame(frame: *const DesktopFrame) {
    let Some(frame) = (unsafe { frame.as_ref() }) else {
        return;
    };
    // The fd is borrowed for this call: keep our own
    let Ok(fd) = unsafe { BorrowedFd::borrow_raw(frame.fd) }.try_clone_to_owned() else {
        release_frame(frame.id);
        return;
    };
    let key = surface_key(frame.source, frame.surface);
    // A newer frame replaces one that wasn't shown yet
    let replaced = match surfaces().get_mut(&key) {
        Some(surface) => surface.frame.replace((*frame, fd)).map(|(old, _)| old.id),
        None => Some(frame.id),
    };
    if let Some(id) = replaced {
        release_frame(id);
    }
}

pub(crate) extern "C" fn metric(
    stream: *const std::ffi::c_char,
    stage: *const std::ffi::c_char,
    seq: u64,
    bytes: u64,
) {
    use wayvr_ipc::metrics;
    if metrics::listening() && !stream.is_null() && !stage.is_null() {
        let text = |text| unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy();
        metrics::emit(&text(stream), &text(stage), seq, bytes);
    }
}

/// Spawns an overlay for each announced monitor; vanished monitors keep theirs (blank) to keep its layout.
pub fn poll_desktop_visibility<T: Default>(
    overlays: &crate::windowing::manager::OverlayWindowManager<T>,
) {
    if !EMBEDDED.load(Ordering::Relaxed) {
        return;
    }
    for (&key, surface) in surfaces().iter_mut() {
        let visible = overlays.iter().any(|(_, overlay)| {
            overlay.config.name == surface.name
                && overlay
                    .config
                    .active_state
                    .as_ref()
                    .is_some_and(|state| state.alpha > 0.05)
        });
        if surface.visible != Some(visible) {
            surface.visible = Some(visible);
            let state = if visible { "visible" } else { "hidden" };
            wayvr_ipc::metrics::event(&surface.connector, state);
            crate::frame_host::send(
                (key >> 32) as u32,
                &wayvr_ipc::frame::ShellMessage::DesktopVisibility {
                    surface: key as u32,
                    visible,
                },
            );
        }
    }
}

static COMMITTED_PLACEMENTS: Mutex<BTreeMap<u32, BTreeMap<u32, CommittedPlacement>>> =
    Mutex::new(BTreeMap::new());
static DETACHMENTS: Mutex<BTreeMap<(u32, u32), Detachment>> = Mutex::new(BTreeMap::new());

struct Detachment {
    placement: wayvr_ipc::virtual_panel::DetachPlacement,
    parent_overlay: Option<Arc<str>>,
    center: glam::Vec3A,
}

pub fn clear_virtual_layout(source: u32) {
    COMMITTED_PLACEMENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&source);
    DETACHMENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(pc, _), _| *pc != source);
}

fn detach_parent_name(source: u32, anchor: &str) -> Option<Arc<str>> {
    let state = crate::frame_host::virtual_state(source);
    state
        .as_ref()
        .and_then(|state| {
            state
                .panels
                .iter()
                .find(|panel| panel.output_name == anchor)
                .map(|panel| virtual_overlay_name(source, panel.surface, &panel.output_name))
        })
        .or_else(|| {
            crate::frame_hosts::for_source(source)
                .map(|pc| Arc::<str>::from(format!("{} {anchor}", pc.id)))
        })
}

pub fn remember_detach<T>(
    overlays: &crate::windowing::manager::OverlayWindowManager<T>,
    source: u32,
    surface: u32,
    placement: wayvr_ipc::virtual_panel::DetachPlacement,
    center: glam::Vec3A,
) {
    let parent = detach_parent_name(source, &placement.anchor)
        .and_then(|name| overlays.overlay_transform(&name).map(|pose| (name, pose)));
    let (parent_overlay, center) = parent.map_or((None, center), |(name, pose)| {
        (Some(name), pose.inverse().transform_point3a(center))
    });
    DETACHMENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((source, surface), Detachment { placement, parent_overlay, center });
}

pub fn detach_pose<T>(
    app: &AppState,
    overlays: &crate::windowing::manager::OverlayWindowManager<T>,
    source: u32,
    placement: &wayvr_ipc::virtual_panel::DetachPlacement,
) -> (glam::Affine3A, glam::Vec2) {
    let parent_name = detach_parent_name(source, &placement.anchor);
    let anchor = parent_name.and_then(|name| {
        overlays.iter().find_map(|(_, overlay)| {
            (overlay.config.name == name)
                .then_some(overlay.config.active_state.as_ref())
                .flatten()
                .map(|state| overlay.config.surface_transform(state.transform))
        })
    });
    let anchor = anchor.unwrap_or_else(|| {
        app.input_state.hmd * glam::Affine3A::from_translation(glam::vec3(0.0, 0.0, -1.5))
    });
    detached_panel_pose(
        anchor,
        &app.input_state.hmd,
        app.session.config.snap_angle_deg,
        placement,
    )
}

fn detached_panel_pose(
    anchor: glam::Affine3A,
    headset: &glam::Affine3A,
    snap_angle: f32,
    placement: &wayvr_ipc::virtual_panel::DetachPlacement,
) -> (glam::Affine3A, glam::Vec2) {
    use wayvr_ipc::virtual_panel::DropEdge;

    let [w, h] = placement.size.map(|dimension| dimension.max(1) as f32);
    let [anchor_w, anchor_h] = placement
        .anchor_size
        .map(|dimension| dimension.max(1) as f32);
    let density = anchor.x_axis.length().max(0.1) / anchor_w.max(anchor_h);
    let major = (w.max(h) * density).clamp(0.3, 3.0);
    let dimensions = glam::vec2(w, h) * (major / w.max(h));
    let right = anchor.x_axis.normalize_or_zero();
    let up = anchor.y_axis.normalize_or_zero();
    let across = placement.offset as f32 * density;
    let horizontal = (anchor_w * density + dimensions.x) * 0.5 + 0.04;
    let vertical = (anchor_h * density + dimensions.y) * 0.5 + 0.04;
    let (x, y) = match placement.edge {
        DropEdge::Left => (-horizontal, -across),
        DropEdge::Right => (horizontal, -across),
        DropEdge::Top => (across, vertical),
        DropEdge::Bottom => (across, -vertical),
    };
    let offset = right * x + up * y;
    let mut pose = glam::Affine3A {
        matrix3: glam::Mat3A::from_cols(right, up, right.cross(up)).mul_scalar(major),
        translation: anchor.translation + offset,
    };
    let from_headset = anchor.translation - headset.translation;
    if let Some(radial) = from_headset.try_normalize()
        && let Some(tangent) = (offset - radial * offset.dot(radial)).try_normalize()
    {
        // Follow the parent's depth around the headset, using the requested
        // edge spacing as arc length rather than moving along the flat panel.
        let radius = from_headset.length();
        let angle = (offset.length() / radius).min(std::f32::consts::FRAC_PI_2);
        let (sin, cos) = angle.sin_cos();
        pose.translation = headset.translation + radius * (radial * cos + tangent * sin);
    }
    realign(&mut pose, headset, major, snap_angle);
    (pose, dimensions)
}

pub fn poll_window_moves<T: Default>(
    app: &AppState,
    overlays: &mut crate::windowing::manager::OverlayWindowManager<T>,
) {
    for movement in crate::frame_host::take_window_moves() {
        let Some(state) = crate::frame_host::virtual_state(movement.source) else {
            continue;
        };
        let Some(panel) = state.panels.iter().find(|panel| {
            panel.surface == movement.surface && panel.fit_to_window == Some(true)
        }) else {
            continue;
        };
        let name = virtual_overlay_name(movement.source, panel.surface, &panel.output_name);
        let Some(id) = overlays.lookup(&name) else {
            continue;
        };
        if app.input_state.is_grabbing_anchor()
            || app.panel_drag.is_some()
            || app.input_state.is_grabbing_overlay(id)
        {
            continue;
        }
        let Some(overlay) = overlays.mut_by_id(id) else {
            continue;
        };
        let scale = overlay.config.backend.surface_scale();
        let Some(state) = overlay
            .config
            .active_state
            .as_mut()
            .filter(|state| state.alpha > 0.05 && state.grabbable)
        else {
            continue;
        };
        let [width, height] = movement.output_size;
        if width == 0 || height == 0 {
            continue;
        }
        let [dx, dy] = movement
            .delta
            .map(|v| v as f32 / width.max(height) as f32 * scale);
        let transform = &mut state.transform;
        transform.translation +=
            (transform.x_axis * dx - transform.y_axis * dy).clamp_length_max(3.0);
        let scale = scalar_scale(transform);
        realign(
            transform,
            &app.input_state.hmd,
            scale,
            app.session.config.snap_angle_deg,
        );
        save_transform(state, app);
        overlay.config.dirty = true;
        layout_changed();
    }
}

const LAYOUT_DEBOUNCE: Duration = Duration::from_millis(350);
const LAYOUT_SPAWN_RETRY: Duration = Duration::from_millis(100);

struct LayoutInput {
    source: u32,
    physical: Vec<PhysicalAnchor>,
    virtuals: Vec<VirtualPanelPose>,
    positions: BTreeMap<u32, [i32; 2]>,
    overlay_poses: Vec<(Arc<str>, Option<glam::Affine3A>)>,
    previous: BTreeMap<u32, CommittedPlacement>,
}

type LayoutJob = JoinHandle<Vec<(LayoutInput, LayoutSolution)>>;

/// One background solve at a time. Only the OpenXR thread accesses overlays and publishes results.
#[derive(Default)]
pub(crate) struct VirtualLayoutSync {
    revision: u64,
    solve_at: Option<Instant>,
    pending: Option<(u64, LayoutJob)>,
    settled_sources: BTreeSet<u32>,
}

impl VirtualLayoutSync {
    pub(crate) fn poll<T: Default>(
        &mut self,
        overlays: &crate::windowing::manager::OverlayWindowManager<T>,
    ) {
        if !EMBEDDED.load(Ordering::Relaxed) || !virtual_auto_sync() {
            return;
        }

        let revision = VIRTUAL_LAYOUT_REVISION.load(Ordering::Acquire);
        let now = Instant::now();
        if self.revision != revision {
            self.revision = revision;
            self.solve_at = Some(now + LAYOUT_DEBOUNCE);
            self.settled_sources.clear();
        }
        if let Some((_, job)) = &self.pending {
            if !job.is_finished() {
                return;
            }
            let (submitted, job) = self.pending.take().expect("finished layout job");
            match job.join() {
                Ok(results) if submitted == revision => {
                    for (input, solution) in results {
                        let source = input.source;
                        if apply_layout(overlays, revision, input, solution) {
                            self.settled_sources.insert(source);
                        } else {
                            self.solve_at = Some(now + LAYOUT_DEBOUNCE);
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    log::error!("Virtual panel layout worker panicked");
                }
            }
        }

        if self.solve_at.is_none_or(|deadline| now < deadline) {
            return;
        }
        let (inputs, waiting_for_spawn) = collect_layout_inputs(overlays, &self.settled_sources);
        self.solve_at = waiting_for_spawn.then_some(now + LAYOUT_SPAWN_RETRY);
        if inputs.is_empty() {
            return;
        }
        if VIRTUAL_LAYOUT_REVISION.load(Ordering::Acquire) != revision {
            return;
        }
        let job = thread::Builder::new()
            .name("virtual-layout".into())
            .spawn(move || {
                inputs
                    .into_iter()
                    .map(|input| {
                        let solution =
                            solve_layout(&input.physical, &input.virtuals, None, &input.previous);
                        (input, solution)
                    })
                    .collect()
            });
        match job {
            Ok(job) => self.pending = Some((revision, job)),
            Err(err) => log::error!("Could not start virtual panel layout worker: {err}"),
        }
    }
}

fn collect_layout_inputs<T: Default>(
    overlays: &crate::windowing::manager::OverlayWindowManager<T>,
    settled_sources: &BTreeSet<u32>,
) -> (Vec<LayoutInput>, bool) {
    let mut inputs = Vec::new();
    let mut waiting_for_spawn = false;
    for (source, _) in crate::frame_host::sources() {
        if settled_sources.contains(&source) {
            continue;
        }
        let Some(vstate) = crate::frame_host::virtual_state(source) else {
            continue;
        };
        if !vstate.capabilities.supported || vstate.panels.is_empty() {
            clear_virtual_layout(source);
            continue;
        }
        let cookie = crate::frame_hosts::for_source(source).map(|pc| pc.id);
        let mut overlay_poses =
            Vec::with_capacity(vstate.physical_monitors.len() + vstate.panels.len());
        let physical: Vec<PhysicalAnchor> = vstate
            .physical_monitors
            .iter()
            .map(|m| {
                let transform = cookie.as_deref().and_then(|id| {
                    let name: Arc<str> = format!("{id} {}", m.name).into();
                    let pose = overlays.overlay_transform(&name);
                    overlay_poses.push((name, pose));
                    pose
                });
                PhysicalAnchor {
                    key: m.name.clone(),
                    logical_pos: m.logical_pos,
                    logical_size: m.logical_size,
                    overlay_transform: transform,
                }
            })
            .collect();
        let mut virtuals = Vec::with_capacity(vstate.panels.len());
        let live_surfaces: BTreeSet<u32> = surfaces()
            .keys()
            .filter(|&&key| (key >> 32) as u32 == source)
            .map(|&key| key as u32)
            .collect();
        let mut detachments = DETACHMENTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        detachments.retain(|(pc, surface), _| {
            *pc != source
                || vstate.panels.iter().any(|panel| panel.surface == *surface)
                || live_surfaces.contains(surface)
        });
        for panel in &vstate.panels {
            let name = virtual_overlay_name(source, panel.surface, &panel.output_name);
            let Some(transform) = overlays.overlay_transform(&name) else {
                waiting_for_spawn = true;
                continue;
            };
            overlay_poses.push((name, Some(transform)));
            let key = (source, panel.surface);
            let attachment = detachments.get(&key).and_then(|detach| {
                use wayvr_ipc::virtual_panel::DropEdge;
                use super::layout_solver::{Attachment, EdgeSide};

                let mut center = transform.translation;
                if let Some(name) = &detach.parent_overlay {
                    center = overlays.overlay_transform(name)?.inverse().transform_point3a(center);
                }
                if center.distance_squared(detach.center) > 0.01_f32.powi(2) {
                    return None;
                }
                let anchor = &detach.placement.anchor;
                let parent_key = vstate.panels.iter().find(|p| &p.output_name == anchor)
                    .map(|p| format!("v:{}", p.surface))
                    .or_else(|| physical.iter().any(|p| &p.key == anchor).then(|| anchor.clone()))?;
                Some(Attachment {
                    parent_key,
                    edge: match detach.placement.edge {
                        DropEdge::Top => EdgeSide::Top,
                        DropEdge::Bottom => EdgeSide::Bottom,
                        DropEdge::Left => EdgeSide::Left,
                        DropEdge::Right => EdgeSide::Right,
                    },
                    offset: detach.placement.offset,
                })
            });
            if attachment.is_none() {
                detachments.remove(&key);
            }
            virtuals.push(VirtualPanelPose {
                surface: panel.surface,
                logical_size: panel.logical_size,
                overlay_transform: transform,
                attachment,
            });
        }
        drop(detachments);
        // A panel without an overlay pose still occupies space in Hyprland.
        if virtuals.len() != vstate.panels.len() {
            continue;
        }
        let previous = COMMITTED_PLACEMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&source)
            .cloned()
            .unwrap_or_default();
        inputs.push(LayoutInput {
            source,
            physical,
            virtuals,
            positions: vstate
                .panels
                .iter()
                .map(|p| (p.surface, p.logical_pos))
                .collect(),
            overlay_poses,
            previous,
        });
    }
    (inputs, waiting_for_spawn)
}

fn apply_layout<T: Default>(
    overlays: &crate::windowing::manager::OverlayWindowManager<T>,
    revision: u64,
    input: LayoutInput,
    solution: LayoutSolution,
) -> bool {
    if input
        .overlay_poses
        .iter()
        .any(|(name, pose)| overlays.overlay_transform(name) != *pose)
    {
        return false;
    }
    {
        let mut placements = COMMITTED_PLACEMENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if VIRTUAL_LAYOUT_REVISION.load(Ordering::Acquire) != revision {
            return false;
        }
        placements.insert(input.source, solution.committed);
    }
    if solution.targets.iter().any(|target| {
        input
            .positions
            .get(&target.surface)
            .is_some_and(|&pos| pos != [target.x, target.y])
    }) {
        crate::frame_host::send(
            input.source,
            &wayvr_ipc::frame::ShellMessage::SyncPanelLayout {
                placements: solution.targets,
                logical_sizes: input
                    .virtuals
                    .iter()
                    .map(|p| (p.surface, p.logical_size))
                    .collect(),
            },
        );
    }
    true
}

fn take_due_layout_save(changed_ms: &AtomicU64, now_ms: u64, defer: bool) -> bool {
    if defer {
        return false;
    }
    let changed = changed_ms.load(Ordering::Relaxed);
    if changed != 0 && now_ms >= changed.saturating_add(1000) {
        changed_ms.store(0, Ordering::Relaxed);
        true
    } else {
        false
    }
}

#[derive(Default)]
pub(crate) struct VirtualPanelHosts {
    revision: u64,
    hosts: BTreeMap<u32, VirtualPanelHost>,
}

struct VirtualPanelHost {
    pc: Option<String>,
    state: Arc<wayvr_ipc::frame::VirtualState>,
}

impl VirtualPanelHosts {
    fn refresh<T>(
        &mut self,
        overlays: &mut crate::windowing::manager::OverlayWindowManager<T>,
    ) -> bool {
        let revision = crate::frame_host::virtual_host_revision();
        if self.revision == revision {
            return false;
        }
        let mut hosts = BTreeMap::new();
        for (source, state) in crate::frame_host::virtual_states() {
            if self
                .hosts
                .get(&source)
                .is_none_or(|old| !Arc::ptr_eq(&old.state, &state))
            {
                for panel in &state.panels {
                    if let Some(saved) = &panel.restore {
                        let name = virtual_overlay_name(source, panel.surface, &panel.output_name);
                        overlays.refresh_virtual_panel(&name, saved);
                    }
                }
            }
            let pc = crate::frame_hosts::identity_id(source);
            hosts.insert(source, VirtualPanelHost { pc, state });
        }
        self.hosts = hosts;
        self.revision = revision;
        true
    }
}

pub(crate) fn poll_surfaces<T>(
    app: &mut AppState,
    overlays: &mut crate::windowing::manager::OverlayWindowManager<T>,
    virtual_hosts: &mut VirtualPanelHosts,
) {
    if !EMBEDDED.load(Ordering::Relaxed) {
        return;
    }
    let forgotten = crate::frame_hosts::take_forgotten_screens();
    if !forgotten.is_empty() {
        surfaces().retain(|_, surface| {
            if !forgotten.iter().any(|name| name == surface.name.as_ref()) {
                return true;
            }
            if let Some((frame, _)) = surface.frame.take() {
                release_frame(frame.id);
            }
            false
        });
        for name in forgotten {
            app.session.config.attribs.retain(|(key, _)| key.as_ref() != name);
            app.tasks
                .enqueue(TaskType::Overlay(OverlayTask::DropImmediate(
                    OverlaySelector::Name(name.into()),
                )));
        }
        app.tasks
            .enqueue(TaskType::Overlay(OverlayTask::SaveLayout));
    }
    overlays.process_virtual_panel_events();
    let retired_virtuals = std::mem::take(
        &mut *RETIRED_VIRTUALS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    overlays.retire_virtual_panels(&retired_virtuals);
    for name in retired_virtuals {
        app.session
            .config
            .attribs
            .retain(|(key, _)| key.as_ref() != name.as_ref());
        app.tasks
            .enqueue(TaskType::Overlay(OverlayTask::DropImmediate(
                OverlaySelector::Name(name),
            )));
    }
    #[cfg(feature = "feat-monado-metrics")]
    {
        let frames = crate::frame_host::take_frames();
        if !CONNECTED.load(Ordering::Relaxed) {
            app.remote_metrics = None;
        } else {
            // A hidden app's frames are discarded on purpose, not dropped
            let hidden = pc_app_hidden();
            if let Some((_, metrics)) = app.remote_metrics.as_mut() {
                metrics.set_paused(hidden);
            }
            if !frames.is_empty() {
                let (updated, metrics) = app.remote_metrics.get_or_insert_with(|| {
                    let mut metrics = crate::backend::openxr::monado_state::MonadoWatchMetrics::default();
                    metrics.set_paused(hidden);
                    (std::time::Instant::now(), metrics)
                });
                *updated = std::time::Instant::now();
                for frame in frames {
                    metrics.ingest_remote(frame.into());
                }
            }
        }
    }
    for (source, surface) in crate::frame_host::take_virtual_reveals() {
        if let Some(name) = surfaces()
            .get(&surface_key(source, surface))
            .filter(|surface| surface.spawned > 0)
            .map(|surface| surface.name.clone())
        {
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                OverlaySelector::Name(name),
                crate::backend::task::ToggleMode::EnsureOn,
            )));
        }
    }
    for error in crate::frame_host::take_errors() {
        toast(app, error);
    }
    for notification in crate::frame_host::take_notifications() {
        use wayvr_ipc::frame::NotificationSource;
        let topic = match notification.source {
            NotificationSource::Desktop => wlx_common::overlays::ToastTopic::DesktopNotification,
            NotificationSource::Overlay => wlx_common::overlays::ToastTopic::XSNotification,
        };
        let toast = crate::overlays::toast::Toast::new(
            topic,
            Some(wgui::i18n::Translation::from_raw_text_string(
                notification.title,
            )),
            wgui::i18n::Translation::from_raw_text_string(notification.body),
        )
        .with_timeout(notification.timeout_seconds)
        .with_sound(notification.sound);
        app.notifications.push(toast.build_raw());
    }
    if crate::frame_host::games_expired() {
        bump_lobby_state();
    }
    // Power key held for a second: power menu
    let down = POWER_KEY_DOWN_MS.load(Ordering::Relaxed);
    if down != 0
        && START.elapsed().as_millis() as u64 >= down + 1000
        && !POWER_KEY_HELD.swap(true, Ordering::Relaxed)
    {
        POWER_MENU_REQUEST.store(true, Ordering::Relaxed);
        SHOW_DASHBOARD.store(true, Ordering::Relaxed);
    }
    if let Some(percent) = VOLUME_TOAST.swap(0, Ordering::Relaxed).checked_sub(1) {
        toast(app, format!("Volume {percent} %"));
    }
    update_floor(app);
    if take_due_layout_save(
        &LAYOUT_CHANGED_MS,
        START.elapsed().as_millis() as u64,
        app.panel_drag.is_some(),
    ) {
        app.tasks
            .enqueue(TaskType::Overlay(OverlayTask::SaveLayout));
    }
    if SHOW_DASHBOARD.swap(false, Ordering::Relaxed) {
        app.tasks
            .enqueue(TaskType::Overlay(OverlayTask::ShowDashboard));
    }
    // Start what was waiting for a connection
    let waiting = std::mem::take(&mut *PENDING_LAUNCH.lock().unwrap());
    for (host, app_id, name) in waiting {
        if let Some(source) = source_for_host(&host) {
            start_app_on(source, &app_id);
            let label = crate::frame_hosts::for_source(source).map_or(host, |pc| pc.name);
            toast(app, format!("Starting {name} on {label}"));
        } else {
            PENDING_LAUNCH
                .lock()
                .unwrap()
                .push_back((host, app_id, name));
        }
    }
    for (&key, surface) in surfaces()
        .iter_mut()
        .filter(|(_, surface)| !surface.registered)
    {
        if let Some(name) =
            crate::frame_hosts::monitor((key >> 32) as u32, &surface.connector)
        {
            surface.name = name.into();
            surface.registered = true;
        }
    }
    let run = RUN.load(Ordering::Relaxed);
    // Screens of earlier sessions come back as placeholders until their PC streams them again
    if SCREENS_SPAWNED_RUN.swap(run, Ordering::Relaxed) != run {
        for name in remembered_screens() {
            let name: Arc<str> = name.into();
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                OverlaySelector::Name(name.clone()),
                SpawnPos::Spread,
                Box::new(move |app| Some(desktop_overlay(name, 0, None, app))),
            )));
        }
    }
    let hosts_changed = virtual_hosts.refresh(overlays);
    let restore_pending = overlays.take_virtual_restore_pending(app);
    if hosts_changed || restore_pending {
        for (&source, host) in &virtual_hosts.hosts {
            if let Some(pc) = &host.pc {
                overlays.restore_virtual_panels(source, pc, &host.state);
            }
        }
    }

    for (&key, surface) in surfaces()
        .iter_mut()
        .filter(|(_, surface)| surface.registered && surface.spawned != run)
    {
        let name = surface.name.clone();
        let source = (key >> 32) as u32;
        // The stream and control messages can arrive in either order. Wait for
        // the descriptor before choosing which set and pose to spawn into.
        let (global, show_on_spawn, reference_long_edge) = if surface.virtual_panel {
            let Some(host) = virtual_hosts.hosts.get(&source) else {
                continue;
            };
            let Some(panel) = host
                .state
                .panels
                .iter()
                .find(|panel| panel.surface == key as u32)
            else {
                continue;
            };
            if let Some(saved) = &panel.restore {
                let Some(pc) = &host.pc else {
                    continue;
                };
                overlays.prepare_virtual_panel(
                    &name,
                    pc.clone(),
                    saved.clone(),
                    surface.initial_long_edge,
                )
            } else {
                (false, true, surface.initial_long_edge)
            }
        } else {
            (false, true, None)
        };
        surface.spawned = run;
        let spawn = crate::frame_host::take_detach_placement(source, key as u32)
            .map_or(SpawnPos::Spread, |placement| SpawnPos::Detached(source, key as u32, placement));
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
            OverlaySelector::Name(name.clone()),
            spawn,
            Box::new(move |app| {
                let mut overlay = desktop_overlay(name, key, reference_long_edge, app);
                overlay.global = global;
                overlay.show_on_spawn = show_on_spawn;
                Some(overlay)
            }),
        )));
    }
}

/// Forwards desktop input to the PC; pointer positions are normalized (0..1) on `POINTER_SURFACE`.
#[derive(Default)]
pub struct PcInput {
    modifiers: u8,
    held: BTreeSet<u16>,
    /// PC last clicked: buttons and keys go there
    source: u32,
}

impl PcInput {
    pub fn release(&mut self) {
        for code in std::mem::take(&mut self.held) {
            enqueue(ShellInput {
                kind: 0,
                code: code.into(),
                source: self.source,
                ..Default::default()
            });
        }
        self.modifiers = 0;
        enqueue(ShellInput {
            kind: 4,
            source: self.source,
            ..Default::default()
        });
    }
}

impl HidProvider for PcInput {
    fn mouse_move(&mut self, pos: DVec2) {
        let key = POINTER_SURFACE.load(Ordering::Relaxed);
        enqueue(ShellInput {
            kind: 2,
            x: pos.x.clamp(0., 1.) as f32,
            y: pos.y.clamp(0., 1.) as f32,
            source: (key >> 32) as u32,
            surface: key as u32,
            ..Default::default()
        });
    }
    fn mouse_move_rel(&mut self, _: DVec2) {}
    fn send_button(&mut self, button: u16, down: bool) {
        let source = (POINTER_SURFACE.load(Ordering::Relaxed) >> 32) as u32;
        // Clicking another PC lets go of what is held on the previous one
        if down && source != self.source {
            PcInput::release(self);
            self.source = source;
        }
        enqueue(ShellInput {
            kind: 1,
            code: button.saturating_sub(0x110).into(),
            x: f32::from(down),
            source: self.source,
            ..Default::default()
        });
    }
    fn wheel(&mut self, delta: WheelDelta) {
        enqueue(ShellInput {
            kind: 3,
            x: delta.x,
            y: delta.y,
            source: (POINTER_SURFACE.load(Ordering::Relaxed) >> 32) as u32,
            ..Default::default()
        });
    }
    fn set_desktop_extent(&mut self, _: DVec2) {}
    fn set_desktop_origin(&mut self, _: DVec2) {}
    fn set_modifiers(&mut self, mods: u8) {
        let changed = self.modifiers ^ mods;
        for bit in 0..8 {
            let mask = 1 << bit;
            if changed & mask != 0 {
                if let Some(key) = MODS_TO_KEYS.get(mask).and_then(|keys| keys.first()) {
                    self.send_key(*key, mods & mask != 0);
                }
            }
        }
        self.modifiers = mods;
    }
    fn send_key(&mut self, key: VirtualKey, down: bool) {
        let code = (key as u16).saturating_sub(8);
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
        enqueue(ShellInput {
            kind: 0,
            code: code.into(),
            x: f32::from(down),
            source: self.source,
            ..Default::default()
        });
    }
    fn set_keymap(&mut self, _: &XkbKeymap) {}
    fn commit(&mut self) {}
    fn release(&mut self) {
        PcInput::release(self);
    }
}

fn desktop_overlay(
    name: Arc<str>,
    key: u64,
    reference_long_edge: Option<NonZeroU32>,
    app: &AppState,
) -> OverlayWindowConfig {
    let mut backend = DesktopOverlay::new(name.clone(), key);
    backend.initial_long_edge = reference_long_edge;
    OverlayWindowConfig {
        name: name.clone(),
        category: OverlayCategory::Screen,
        show_on_spawn: true,
        input_focus: Some(InputFocus::PhysicalScreen),
        default_state: OverlayWindowState {
            positioning: app.session.config.default_positioning.into(),
            grabbable: true,
            interactable: true,
            transform: glam::Affine3A::from_scale_rotation_translation(
                glam::Vec3::splat(1.5),
                glam::Quat::IDENTITY,
                glam::vec3(0., 0., -1.),
            ),
            ..Default::default()
        },
        ..OverlayWindowConfig::from_backend(Box::new(backend))
    }
}

pub(crate) struct DesktopOverlay {
    name: Arc<str>,
    key: u64,
    /// Shown while the PC isn't streaming this screen, in the monitor's aspect, with the state it shows; a click
    /// connects
    offline: Option<(GuiPanel<()>, [String; 3])>,
    /// Redraw without a new frame: edit mode left its panel in the swapchain image
    redraw: bool,
    meta: Option<FrameMeta>,
    /// Keep the first stream's pixel density through mode changes and reconnects.
    initial_long_edge: Option<NonZeroU32>,
    /// Luma and chroma views of the frame being shown
    planes: Option<(Arc<ImageView>, Arc<ImageView>)>,
    /// Decoder buffer of the frame being shown, released once a newer one is: WayVR waits for the previous
    /// frame's GPU work before rendering the next
    shown: Option<u64>,
    /// The decoder cycles through a fixed pool of DMA-bufs: import each once
    imports: HashMap<u64, (Arc<ImageView>, Arc<ImageView>)>,
    renderer: Option<Nv12ScreenPipeline>,
    /// Pointer and monitor pixel of the last hover, to leave the PC's mouse alone under a resting controller
    last_hover: Option<(usize, [i32; 2])>,
}

/// What a screen without a picture says: its state, why, and what a click does
fn screen_state(name: &str) -> [String; 3] {
    use crate::frame_hosts::Connection;
    use wayvr_ipc::frame::MonitorStatus;
    if let Some((source, _, _)) = parse_virtual_overlay_name(name) {
        let line = |status: &str| [status.to_owned(), String::new(), String::new()];
        return if crate::frame_host::is_connected(source) {
            line("Waiting for virtual panel…")
        } else {
            line("Disconnected")
        };
    }
    let Some(pc) = crate::frame_hosts::owner(name) else {
        return ["Unknown PC".into(), String::new(), String::new()];
    };
    let connect = || "Click to connect".to_owned();
    let line = |status: &str, detail: String| [status.to_owned(), detail, String::new()];
    let Some(source) = pc.source else {
        return match pc.connection {
            Connection::Connecting | Connection::Connected => line("Connecting…", String::new()),
            Connection::Pairing => line("Waiting for PIN", String::new()),
            Connection::Error => ["Connection failed".into(), pc.detail, connect()],
            _ if pc.available && !pc.compatible => line("Incompatible version", String::new()),
            _ if pc.available => ["Disconnected".into(), String::new(), connect()],
            _ => ["PC not found".into(), String::new(), connect()],
        };
    };
    let Some(capture) = crate::frame_host::capture(source) else {
        return line("Waiting for picture…", String::new());
    };
    if let Some(error) = capture.failed {
        return line("Capture failed", error);
    }
    let connector = crate::frame_hosts::monitor_label(name).unwrap_or_default();
    match capture.monitors.into_iter().find(|(known, _)| *known == connector) {
        None => line("Monitor not found", format!("{} has no {connector}", pc.name)),
        Some((_, MonitorStatus::Queued)) => line("Waiting for screen sharing", String::new()),
        Some((_, MonitorStatus::Dialog)) => line(
            &format!("Accept screen sharing on {}", pc.name),
            format!("Pick {connector} in the dialog"),
        ),
        Some((_, MonitorStatus::Streaming)) => line("Waiting for picture…", String::new()),
        Some((_, MonitorStatus::Failed(error))) => line("Capture failed", error),
    }
}

impl DesktopOverlay {
    fn new(name: Arc<str>, key: u64) -> Self {
        Self {
            name,
            key,
            offline: None,
            redraw: false,
            meta: None,
            initial_long_edge: None,
            planes: None,
            shown: None,
            imports: HashMap::new(),
            renderer: None,
            last_hover: None,
        }
    }

    /// The placeholder, rebuilt when what it says changes
    fn placeholder(&mut self, app: &mut AppState) -> anyhow::Result<ShouldRender> {
        let state = screen_state(&self.name);
        if self.offline.as_ref().is_none_or(|(_, shown)| *shown != state) {
            self.offline = Some((self.offline_panel(app, &state)?, state));
        }
        self.offline.as_mut().unwrap().0.should_render(app)
    }

    fn offline_panel(&self, app: &mut AppState, state: &[String; 3]) -> anyhow::Result<GuiPanel<()>> {
        // Keep the overlay's shape: the monitor's last aspect, 16:9 before any frame
        let [width, height] = self.meta.map_or([1920, 1080], |meta| meta.extent);
        let panel_w = 1280u32;
        let panel_h = (u64::from(panel_w) * u64::from(height) / u64::from(width.max(1))) as u32;
        let title = if let Some((source, id, connector)) = parse_virtual_overlay_name(&self.name) {
            crate::frame_host::virtual_state(source)
                .and_then(|state| {
                    state
                        .panels
                        .iter()
                        .find(|panel| panel.surface == id)
                        .map(|panel| panel.title.clone())
                })
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| connector.to_owned())
        } else {
            crate::frame_hosts::screen_title(&self.name)
        };
        let mut panel = GuiPanel::new_from_template(
            app,
            "gui/frame-screen-offline.xml",
            (),
            NewGuiPanelParams {
                extra_vars: [
                    ("name".into(), title.into()),
                    ("status".into(), state[0].clone().into()),
                    ("detail".into(), state[1].clone().into()),
                    ("hint".into(), state[2].clone().into()),
                    ("panel_w".into(), panel_w.to_string().into()),
                    ("panel_h".into(), panel_h.to_string().into()),
                ]
                .into(),
                ..Default::default()
            },
        )?;
        panel.update_layout(app)?;
        panel.init(app)?;
        Ok(panel)
    }
}

impl Drop for DesktopOverlay {
    fn drop(&mut self) {
        if let Some(id) = self.shown.take() {
            release_frame(id);
        }
    }
}

impl OverlayBackend for DesktopOverlay {
    fn surface_scale(&self) -> f32 {
        self.initial_long_edge.zip(self.meta).map_or(1.0, |(initial, meta)| {
            let [width, height] = meta.extent;
            width.max(height) as f32 / initial.get() as f32
        })
    }

    fn init(&mut self, _: &mut AppState) -> anyhow::Result<()> {
        Ok(())
    }
    fn pause(&mut self, _: &mut AppState) -> anyhow::Result<()> {
        Ok(())
    }
    fn resume(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        self.redraw = true;
        match &mut self.offline {
            Some((offline, _)) => offline.resume(app),
            None => Ok(()),
        }
    }
    fn should_render(&mut self, app: &mut AppState) -> anyhow::Result<ShouldRender> {
        // Bound by name: the key of a monitor can differ between sessions, and remembered screens start without one
        let latest = match surfaces()
            .iter_mut()
            .find(|(_, surface)| surface.name == self.name)
        {
            Some((&key, surface)) => {
                self.key = key;
                let frame = surface.frame.take();
                if let Some((frame, _)) = &frame {
                    wayvr_ipc::metrics::emit(&surface.connector, "shown", frame.id, 0);
                }
                frame
            }
            None => {
                self.planes = None;
                if let Some(id) = self.shown.take() {
                    release_frame(id);
                }
                self.imports.clear();
                self.renderer = None;
                return self.placeholder(app);
            }
        };
        if latest.is_some() {
            self.offline = None;
        } else if self.offline.is_some() || self.planes.is_none() {
            // Connected, first frame still on its way: keep the placeholder (a fresh screen has nothing else)
            return self.placeholder(app);
        }
        if let Some((frame, fd)) = latest {
            let extent = [frame.width, frame.height];
            if self.meta.is_some_and(|old| old.extent != extent) || self.imports.len() > 32 {
                self.imports.clear();
            }
            if !self.imports.contains_key(&frame.id) {
                let plane =
                    |format, size: [u32; 2], offset: u64| -> anyhow::Result<Arc<ImageView>> {
                        let image = app.gfx.import_dmabuf(&DmabufImportInfo {
                            extent: [size[0], size[1], 1],
                            format,
                            fd: fd.as_raw_fd(),
                            modifier: Some(0),
                            plane_layouts: vec![DmabufPlaneLayout {
                                offset,
                                row_pitch: frame.stride.into(),
                            }],
                        })?;
                        app.gfx.create_image_view(image)
                    };
                let planes = plane(Format::R8_UNORM, extent, 0).and_then(|luma| {
                    let chroma = plane(
                        Format::R8G8_UNORM,
                        [frame.width.div_ceil(2), frame.height.div_ceil(2)],
                        frame.chroma_offset,
                    )?;
                    Ok((luma, chroma))
                });
                // A frame that didn't import goes back to the decoder, which has only a few
                let planes = planes.inspect_err(|_| release_frame(frame.id))?;
                self.imports.insert(frame.id, planes);
            }
            self.planes = self.imports.get(&frame.id).cloned();
            if let Some(old) = self.shown.replace(frame.id)
                && old != frame.id
            {
                release_frame(old);
            }
            let meta = FrameMeta {
                extent,
                ..Default::default()
            };
            // Also after a disconnect, which drops the renderer but keeps the size for the placeholder
            if self.renderer.is_none() || self.meta.is_none_or(|old| old.extent != extent) {
                self.renderer = Some(Nv12ScreenPipeline::new(&meta, app)?);
            }
            if wayvr_ipc::frame::is_virtual_surface(self.key as u32) && self.initial_long_edge.is_none() {
                self.initial_long_edge = NonZeroU32::new(frame.width.max(frame.height));
            }
            self.meta = Some(meta);
            Ok(ShouldRender::Should)
        } else {
            Ok(match (self.planes.is_some(), std::mem::take(&mut self.redraw)) {
                (true, true) => ShouldRender::Should,
                (true, false) => ShouldRender::Can,
                (false, _) => ShouldRender::Unable,
            })
        }
    }
    fn render(
        &mut self,
        app: &mut AppState,
        resources: &mut RenderResources,
    ) -> anyhow::Result<()> {
        if let Some((offline, _)) = &mut self.offline {
            return offline.render(app, resources);
        }
        let (luma, chroma) = self.planes.clone().unwrap();
        self.renderer
            .as_mut()
            .unwrap()
            .render(luma, chroma, app, resources)?;
        let surface = self.key as u32;
        if wayvr_ipc::frame::is_virtual_surface(surface) && let Some(meta) = self.meta {
            crate::frame_host::virtual_frame_rendered((self.key >> 32) as u32, surface, meta.extent);
        }
        Ok(())
    }
    fn frame_meta(&mut self) -> Option<FrameMeta> {
        match &mut self.offline {
            Some((offline, _)) => offline.frame_meta(),
            None => self.meta,
        }
    }
    fn notify(&mut self, _: &mut AppState, _: OverlayEventData) -> anyhow::Result<()> {
        Ok(())
    }
    // WayVR's own screen input (cursor owner, move throttle, click freeze, left-handed mode, scrolling) on
    // this surface's normalized coordinates
    fn on_hover(&mut self, app: &mut AppState, hit: &PointerHit) -> HoverResult {
        if let Some((offline, _)) = &mut self.offline {
            return offline.on_hover(app, hit);
        }
        // A pointer that didn't move doesn't move the mouse, so the PC's own mouse keeps working
        if let Some(meta) = self.meta {
            let pixel = [
                (hit.uv.x * meta.extent[0] as f32).round() as i32,
                (hit.uv.y * meta.extent[1] as f32).round() as i32,
            ];
            if self.last_hover.replace((hit.pointer, pixel)) == Some((hit.pointer, pixel)) {
                // Still counts as pointing at this PC, which keeps the cursor from the other laser
                app.input_state.cursors.hover(self.key >> 32, hit.pointer);
                return HoverResult::consume();
            }
        }
        POINTER_SURFACE.store(self.key, Ordering::Relaxed);
        screen_hover(app, hit, hit.uv, self.key >> 32)
    }
    fn on_left(&mut self, app: &mut AppState, pointer: usize) {
        if let Some((offline, _)) = &mut self.offline {
            offline.on_left(app, pointer);
        }
    }
    fn on_pointer(&mut self, app: &mut AppState, hit: &PointerHit, pressed: bool) {
        if self.offline.is_some() {
            // Only ever connects: another screen of the same PC may already be streaming
            if pressed && !is_virtual_overlay_name(&self.name) {
                connect_screen_host(app, &self.name);
            }
            return;
        }
        POINTER_SURFACE.store(self.key, Ordering::Relaxed);
        screen_pointer(app, hit, pressed, hit.uv, self.key >> 32);
    }
    fn on_scroll(&mut self, app: &mut AppState, hit: &PointerHit, delta: WheelDelta) {
        if self.offline.is_none() {
            POINTER_SURFACE.store(self.key, Ordering::Relaxed);
            screen_scroll(app, hit, delta, self.key >> 32);
        }
    }
    fn get_interaction_transform(&mut self) -> Option<Affine2> {
        match &mut self.offline {
            Some((offline, _)) => offline.get_interaction_transform(),
            None => self.meta.map(|meta| ui_transform(meta.extent)),
        }
    }
    fn get_attrib(&self, _: BackendAttrib) -> Option<BackendAttribValue> {
        None
    }
    fn set_attrib(&mut self, _: &mut AppState, _: BackendAttribValue) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_panel_faces_the_headset_at_its_parents_depth() {
        use wayvr_ipc::virtual_panel::{DetachPlacement, DropEdge};

        let headset = glam::Affine3A::from_translation(glam::vec3(0.3, 1.5, 0.1));
        let mut anchor = glam::Affine3A::from_translation(glam::vec3(-0.5, 1.35, -1.7));
        realign(&mut anchor, &headset, 1.5, 0.0);
        for (edge, direction) in [
            (DropEdge::Right, anchor.x_axis),
            (DropEdge::Left, -anchor.x_axis),
            (DropEdge::Top, anchor.y_axis),
            (DropEdge::Bottom, -anchor.y_axis),
        ] {
            let placement = DetachPlacement {
                anchor: "parent".into(),
                anchor_size: [1600, 900],
                edge,
                size: [1200, 800],
                offset: 120,
            };
            let (pose, dimensions) = detached_panel_pose(anchor, &headset, 0.0, &placement);
            let radius = anchor.translation.distance(headset.translation);
            let to_headset = headset.translation - pose.translation;
            assert!((to_headset.length() - radius).abs() < 1e-5);
            assert!(pose.z_axis.normalize().dot(to_headset.normalize()) > 0.9999);
            assert!((pose.translation - anchor.translation).dot(direction) > 0.0);
            assert!((pose.x_axis.length() - dimensions.max_element()).abs() < 1e-5);
        }
    }

    #[test]
    fn virtual_desktop_keeps_pixel_density_as_either_edge_grows() {
        let mut desktop = DesktopOverlay::new("test panel".into(), 0);
        desktop.initial_long_edge = std::num::NonZeroU32::new(1200);
        for extent in [[1200, 800], [1600, 800], [1200, 1400]] {
            desktop.meta = Some(FrameMeta {
                extent,
                ..Default::default()
            });
            let uv_per_unit = desktop.get_interaction_transform().unwrap().matrix2;
            let dimensions = [uv_per_unit.x_axis.x, -uv_per_unit.y_axis.y]
                .map(|axis| desktop.surface_scale() / axis);
            for axis in 0..2 {
                assert!((dimensions[axis] - extent[axis] as f32 / 1200.0).abs() < 0.0001);
            }
        }
    }

    #[test]
    fn layout_save_waits_until_panel_drag_finishes() {
        let changed_ms = AtomicU64::new(5_000);
        assert!(!take_due_layout_save(&changed_ms, 5_999, false));
        assert_eq!(changed_ms.load(Ordering::Relaxed), 5_000);

        assert!(!take_due_layout_save(&changed_ms, 6_000, true));
        assert_eq!(changed_ms.load(Ordering::Relaxed), 5_000);

        assert!(take_due_layout_save(&changed_ms, 6_000, false));
        assert_eq!(changed_ms.load(Ordering::Relaxed), 0);

        assert!(!take_due_layout_save(&changed_ms, 7_000, false));
    }
}
