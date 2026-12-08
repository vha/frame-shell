use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::f32::consts::PI;

use glam::{Affine3A, Mat3A, Quat, Vec2, Vec3A};

use idmap_derive::IntegerId;
use smallvec::{SmallVec, smallvec};
use strum::{AsRefStr, EnumIs};
use wayvr_ipc::packet_client::{HandsfreeAction, HandsfreeParams};
use wlx_common::common::LeftRight;
use wlx_common::windowing::{OverlayWindowState, Positioning};

use crate::backend::task::{InputTask, OverlayTask};
use crate::overlays::anchor::{ANCHOR_NAME, GRAB_HELP_NAME};
use crate::overlays::keyboard::KEYBOARD_NAME;
use crate::overlays::watch::WATCH_NAME;
use crate::state::{AppSession, AppState};
use crate::subsystem::hid::WheelDelta;
use crate::subsystem::input::InputFocus;
use crate::windowing::backend::OverlayEventData;
use crate::windowing::manager::OverlayWindowManager;
use crate::windowing::window::{self, OverlayCategory, OverlayWindowData, realign, scalar_scale};
use crate::windowing::{OverlayID, OverlaySelector, raycast_overlay};

use super::task::TaskType;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockMode {
    #[default]
    None,
    PrimaryClick,
    All,
}

#[derive(Clone, Default)]
pub struct HoverResult {
    pub haptics: Option<Haptics>,
    /// If true, the laser shows at this position and no further raycasting will be done.
    pub consume: bool,
}

impl HoverResult {
    pub fn consume() -> Self {
        HoverResult {
            consume: true,
            ..Default::default()
        }
    }
}

pub struct TrackedDevice {
    pub soc: Option<f32>,
    pub charging: bool,
    pub role: TrackedDeviceRole,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, IntegerId, AsRefStr)]
pub enum TrackedDeviceRole {
    None,
    Hmd,
    LeftHand,
    RightHand,
    Tracker,
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, EnumIs)]
pub enum FocusPickState {
    None,
    /// aiming to pick the focus
    Aiming,
    /// picking the focus. this will be consumed on valid on_hover
    Picking,
}

pub struct InputState {
    pub hmd: Affine3A,
    pub(crate) hmd_position_valid: bool,
    /// Midpoint between the eyes, in head space
    pub eye_center: Vec3A,
    pub ipd: f32,
    pub eye_gaze: Option<Affine3A>,
    pub pointers: [Pointer; 2],
    pub devices: Vec<TrackedDevice>,
    pub handsfree_state: PointerState,
    pub picking_focus: FocusPickState,
    pub cursors: Cursors,
    processes: Vec<Child>,
    disable_lerp_until: Instant,
    pub head_yaw_total: f64,
    head_last_yaw: Option<f64>,
}

impl InputState {
    pub(crate) fn is_grabbing(&self) -> bool {
        self.pointers
            .iter()
            .any(|pointer| pointer.interaction.grabbed.is_some())
    }

    pub(crate) fn is_grabbing_anchor(&self) -> bool {
        self.pointers.iter().any(|pointer| {
            pointer
                .interaction
                .grabbed
                .is_some_and(|grab| grab.grab_anchor)
        })
    }

    pub(crate) fn is_grabbing_overlay(&self, id: OverlayID) -> bool {
        self.pointers.iter().any(|pointer| {
            pointer.interaction.grabbed.is_some_and(|grab| grab.grabbed_id == id)
        })
    }

    pub fn new() -> Self {
        Self {
            hmd: Affine3A::IDENTITY,
            hmd_position_valid: false,
            eye_center: Vec3A::ZERO,
            ipd: 0.0,
            eye_gaze: None,
            pointers: [Pointer::new(0), Pointer::new(1)],
            devices: Vec::new(),
            processes: Vec::new(),
            handsfree_state: PointerState::default(),
            picking_focus: FocusPickState::None,
            cursors: Cursors::default(),
            disable_lerp_until: Instant::now(),
            head_yaw_total: 0.0,
            head_last_yaw: None,
        }
    }

    pub fn should_disable_lerp(&self) -> bool {
        self.disable_lerp_until > Instant::now()
    }

    pub fn stop_picking(&mut self) {
        if !self.picking_focus.is_none() {
            self.picking_focus = FocusPickState::None;
            self.disable_lerp_until = Instant::now() + Duration::from_millis(250);
        }
    }

    fn update_head_rot(&mut self) {
        let orientation = Quat::from_mat3a(&self.hmd.matrix3);

        let qy = orientation.y as f64;
        let qw = orientation.w as f64;

        if qy * qy + qw * qw < 1e-10 {
            debug_assert!(false);
            return;
        }

        let yaw = 2.0 * qy.atan2(qw);
        if !yaw.is_finite() {
            debug_assert!(false);
            return;
        }

        let Some(last) = self.head_last_yaw else {
            self.head_last_yaw = Some(yaw);
            return;
        };

        let mut delta = (yaw - last).rem_euclid(std::f64::consts::TAU);
        if delta > std::f64::consts::PI {
            delta -= std::f64::consts::TAU;
        }

        if delta.abs() <= std::f64::consts::PI / 4.0 {
            self.head_yaw_total -= delta;
        }

        self.head_last_yaw = Some(yaw);
    }

    pub fn apply_handsfree_action(&mut self, params: HandsfreeParams) {
        const fn set_true(v: &mut bool) {
            *v = true;
        }
        const fn set_false(v: &mut bool) {
            *v = false;
        }
        const fn toggle(v: &mut bool) {
            *v = !*v;
        }

        let (action, apply) = match params {
            HandsfreeParams::SetMode(_) => {
                return;
            }
            HandsfreeParams::Press(action) => (action, set_true as fn(&mut bool)),
            HandsfreeParams::Release(action) => (action, set_false as fn(&mut bool)),
            HandsfreeParams::Toggle(action) => (action, toggle as fn(&mut bool)),
            HandsfreeParams::Scroll(val) => {
                self.handsfree_state.scroll_y = val;
                return;
            }
        };

        match action {
            HandsfreeAction::Click => apply(&mut self.handsfree_state.click),
            HandsfreeAction::RightModifier => apply(&mut self.handsfree_state.click_modifier_right),
            HandsfreeAction::MiddleModifier => {
                apply(&mut self.handsfree_state.click_modifier_middle);
            }
            HandsfreeAction::Grab => apply(&mut self.handsfree_state.grab),
        }
    }

    pub fn handle_task(&mut self, task: InputTask) {
        match task {
            InputTask::Haptics { device, haptics } => {
                if let Some(pointer) = self.pointers.get_mut(device) {
                    pointer.pending_haptics = Some(haptics);
                } else {
                    log::warn!("Can't trigger haptics on non-existing device: {device}");
                }
            }
        }
    }

    pub fn pre_update(&mut self) {
        self.pointers[0].before = self.pointers[0].now;
        self.pointers[1].before = self.pointers[1].now;
        self.cursors.next_frame();
    }

    pub fn post_update(&mut self, session: &AppSession) {
        self.update_head_rot();

        for hand in &mut self.pointers {
            #[cfg(debug_assertions)]
            debug_print_hand(hand);

            // Prevent the mode from changing during a click
            if !hand.before.any_click() {
                if hand.now.click_right || hand.now.click_modifier_right {
                    hand.interaction.mode = PointerMode::Right;
                    continue;
                }

                if hand.now.click_middle || hand.now.click_modifier_middle {
                    hand.interaction.mode = PointerMode::Middle;
                    continue;
                }

                let hmd_up = self.hmd.transform_vector3a(Vec3A::Y);
                let dot = hmd_up.dot(hand.pose.transform_vector3a(Vec3A::X))
                    * 2.0f32.mul_add(-(hand.idx as f32), 1.0);

                hand.interaction.mode = if dot < -0.85 {
                    PointerMode::Right
                } else if dot > 0.7 {
                    PointerMode::Middle
                } else {
                    PointerMode::Left
                };

                let middle_click_orientation = false;
                let right_click_orientation = false;
                match hand.interaction.mode {
                    PointerMode::Middle => {
                        if !middle_click_orientation {
                            hand.interaction.mode = PointerMode::Left;
                        }
                    }
                    PointerMode::Right if !right_click_orientation => {
                        hand.interaction.mode = PointerMode::Left;
                    }
                    _ => {}
                }
            }

            if hand.now.alt_click != hand.before.alt_click {
                // Reap previous processes
                self.processes
                    .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));

                let mut args = if hand.now.alt_click {
                    session.config.alt_click_down.iter()
                } else {
                    session.config.alt_click_up.iter()
                };

                if let Some(program) = args.next()
                    && let Ok(child) = Command::new(program).args(args).spawn()
                {
                    self.processes.push(child);
                }
            }
        }
    }
}

/// A mouse cursor that screens share: the local desktop's, or one PC's (its source id)
pub type CursorId = u64;
pub const LOCAL_CURSOR: CursorId = u64::MAX;

struct CursorState {
    id: CursorId,
    owner: usize,
    /// Moves wait until then (move throttle, click freeze)
    next_move: Instant,
}

/// Which laser drives each cursor: only its owner moves it, so lasers on two screens of one cursor don't fight
#[derive(Default)]
pub struct Cursors {
    cursors: Vec<CursorState>,
    /// The cursor each laser points at, this frame and the last (hovers run in hand order)
    hovering: [Option<CursorId>; 2],
    hovered: [Option<CursorId>; 2],
}

impl Cursors {
    const fn next_frame(&mut self) {
        self.hovered = self.hovering;
        self.hovering = [None, None];
    }

    /// A hover of `pointer` on a screen of `cursor`: true if it may move the cursor now. It takes the cursor
    /// while the owner points at none of that cursor's screens.
    pub fn hover(&mut self, cursor: CursorId, pointer: usize) -> bool {
        self.hovering[pointer] = Some(cursor);
        let owner_busy = self
            .cursors
            .iter()
            .find(|c| c.id == cursor)
            .is_some_and(|c| {
                c.owner != pointer
                    && (self.hovering[c.owner] == Some(cursor)
                        || self.hovered[c.owner] == Some(cursor))
            });
        if owner_busy {
            return false;
        }
        self.take(cursor, pointer);
        self.state(cursor).next_move <= Instant::now()
    }

    /// A click or scroll takes the cursor
    pub fn take(&mut self, cursor: CursorId, pointer: usize) {
        self.state(cursor).owner = pointer;
    }

    /// No moves of `cursor` for `millis`
    pub fn hold(&mut self, cursor: CursorId, millis: u64) {
        self.state(cursor).next_move = Instant::now() + Duration::from_millis(millis);
    }

    fn state(&mut self, cursor: CursorId) -> &mut CursorState {
        let idx = match self.cursors.iter().position(|c| c.id == cursor) {
            Some(idx) => idx,
            None => {
                self.cursors.push(CursorState {
                    id: cursor,
                    owner: 0,
                    next_move: Instant::now(),
                });
                self.cursors.len() - 1
            }
        };
        &mut self.cursors[idx]
    }
}

#[cfg(debug_assertions)]
fn debug_print_hand(hand: &Pointer) {
    {
        if hand.now.click != hand.before.click {
            log::debug!("Hand {}: click {}", hand.idx, hand.now.click);
        }
        if hand.now.click_right != hand.before.click_right {
            log::debug!("Hand {}: click_right {}", hand.idx, hand.now.click_right);
        }
        if hand.now.click_middle != hand.before.click_middle {
            log::debug!("Hand {}: click_middle {}", hand.idx, hand.now.click_middle);
        }
        if hand.now.grab != hand.before.grab {
            log::debug!("Hand {}: grab {}", hand.idx, hand.now.grab);
        }
        if hand.now.grab_float != hand.before.grab_float {
            log::debug!("Hand {}: grab {}", hand.idx, hand.now.grab);
        }
        if hand.now.alt_click != hand.before.alt_click {
            log::debug!("Hand {}: alt_click {}", hand.idx, hand.now.alt_click);
        }
        if hand.now.show_hide != hand.before.show_hide {
            log::debug!("Hand {}: show_hide {}", hand.idx, hand.now.show_hide);
        }
        if hand.now.toggle_dashboard != hand.before.toggle_dashboard {
            log::debug!(
                "Hand {}: toggle_dashboard {}",
                hand.idx,
                hand.now.toggle_dashboard
            );
        }
        if hand.now.reveal_watch != hand.before.reveal_watch {
            log::debug!("Hand {}: reveal_watch {}", hand.idx, hand.now.reveal_watch);
        }
        if hand.now.space_drag != hand.before.space_drag {
            log::debug!("Hand {}: space_drag {}", hand.idx, hand.now.space_drag);
        }
        if hand.now.space_rotate != hand.before.space_rotate {
            log::debug!("Hand {}: space_rotate {}", hand.idx, hand.now.space_rotate);
        }
        if hand.now.space_reset != hand.before.space_reset {
            log::debug!("Hand {}: space_reset {}", hand.idx, hand.now.space_reset);
        }
        if hand.now.click_modifier_right != hand.before.click_modifier_right {
            log::debug!(
                "Hand {}: click_modifier_right {}",
                hand.idx,
                hand.now.click_modifier_right
            );
        }
        if hand.now.click_modifier_middle != hand.before.click_modifier_middle {
            log::debug!(
                "Hand {}: click_modifier_middle {}",
                hand.idx,
                hand.now.click_modifier_middle
            );
        }
    }
}

pub struct InteractionState {
    pub mode: PointerMode,
    pub grabbed: Option<GrabData>,
    grab_needs_release: bool,
    pub clicked_id: Option<OverlayID>,
    pub hovered_id: Option<OverlayID>,
    /// For a button bound to both click and space_drag: whether its current press clicks (true) or drags (false)
    pub shared_press_clicks: Option<bool>,
    /// How much of this hand's input is withheld from the running game.
    pub block_input: BlockMode,
    pub should_block_poses: bool,
    pub kbd_block_activated: bool,
}

impl Default for InteractionState {
    fn default() -> Self {
        Self {
            mode: PointerMode::Left,
            grabbed: None,
            grab_needs_release: false,
            clicked_id: None,
            hovered_id: None,
            shared_press_clicks: None,
            block_input: BlockMode::None,
            should_block_poses: false,
            kbd_block_activated: false,
        }
    }
}

pub struct Pointer {
    pub idx: usize,
    pub pose: Affine3A,
    pub raw_pose: Affine3A,
    pub now: PointerState,
    pub before: PointerState,
    pub pending_haptics: Option<Haptics>,
    pub(super) interaction: InteractionState,
    pub tracked: bool,
    pub(crate) position_tracked: bool,
    pub handsfree: bool,
    /// distance of the most recent ray hit on a wayland client window, used for drag n drop
    pub last_wvr_hit_distance: Option<f32>,
}

impl Pointer {
    fn grab_started(&self) -> bool {
        self.now.grab && !self.before.grab && !self.interaction.grab_needs_release
    }

    pub fn new(idx: usize) -> Self {
        debug_assert!(idx == 0 || idx == 1);
        Self {
            idx,
            pose: Affine3A::IDENTITY,
            raw_pose: Affine3A::IDENTITY,
            now: PointerState::default(),
            before: PointerState::default(),
            pending_haptics: None,
            interaction: InteractionState::default(),
            tracked: false,
            position_tracked: false,
            handsfree: false,
            last_wvr_hit_distance: None,
        }
    }

    pub const fn hand(&self) -> Option<LeftRight> {
        match self.idx {
            0 => Some(LeftRight::Left),
            1 => Some(LeftRight::Right),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PointerState {
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub click: bool,
    pub click_right: bool,
    pub click_middle: bool,
    pub grab: bool,
    pub grab_float: bool,
    pub alt_click: bool,
    pub show_hide: bool,
    pub toggle_dashboard: bool,
    pub reveal_watch: bool,
    pub space_drag: bool,
    pub space_rotate: bool,
    pub space_reset: bool,
    pub recenter: bool,
    pub click_modifier_right: bool,
    pub click_modifier_middle: bool,
    pub move_mouse: bool,
}

impl PointerState {
    pub const fn any_click(&self) -> bool {
        self.click || self.click_right || self.click_middle
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PointerHit {
    pub pointer: usize,
    pub overlay: OverlayID,
    pub mode: PointerMode,
    pub uv: Vec2,
}

#[derive(Clone, Copy)]
pub struct Haptics {
    pub intensity: f32,
    pub duration: f32,
    pub frequency: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct RayHit {
    overlay: OverlayID,
    global_pos: Vec3A,
    local_pos: Vec2,
    dist: f32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GrabData {
    pub offset: Affine3A,
    pub grabbed_id: OverlayID,
    pub grab_anchor: bool,
    handsfree: bool,
    /// Anchor grabs move and turn the group about its center (in anchor space), not the anchor itself
    pub pivot: Vec3A,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrabEnd {
    Released,
    TrackingLost,
    InputChanged,
    OverlayUnavailable,
}

impl GrabData {
    fn end_reason(&self, pointer: &Pointer, overlay_available: bool) -> Option<GrabEnd> {
        if !pointer.tracked {
            Some(GrabEnd::TrackingLost)
        } else if pointer.handsfree != self.handsfree {
            Some(GrabEnd::InputChanged)
        } else if !overlay_available {
            Some(GrabEnd::OverlayUnavailable)
        } else {
            (!pointer.now.grab).then_some(GrabEnd::Released)
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum PointerMode {
    #[default]
    Left,
    Right,
    Middle,
    Special,
}

pub struct PointerLine {
    pub mode: PointerMode,
    pub a: Vec3A,
    pub b: Vec3A,
}

fn populate_lines(
    lines: &mut Vec<PointerLine>,
    pointer: &Pointer,
    maybe_hit: Option<(PointerHit, RayHit)>,
    hmd: &Affine3A,
) {
    let Some((hit, raw_hit)) = maybe_hit else {
        return;
    };

    if pointer.handsfree {
        const HALF_SIZE: f32 = 0.01;

        // horizontal arm
        lines.push(PointerLine {
            mode: hit.mode,
            a: raw_hit.global_pos - (hmd.x_axis * HALF_SIZE),
            b: raw_hit.global_pos + (hmd.x_axis * HALF_SIZE),
        });

        // vertical arm
        lines.push(PointerLine {
            mode: PointerMode::Special,
            a: raw_hit.global_pos - (hmd.y_axis * HALF_SIZE),
            b: raw_hit.global_pos + (hmd.y_axis * HALF_SIZE),
        });
    } else {
        lines.push(PointerLine {
            mode: hit.mode,
            a: pointer.pose.translation,
            b: raw_hit.global_pos,
        });
    }
}

fn update_focus(app: &mut AppState, overlay_input_focus: Option<InputFocus>) {
    if let Some(f) = &overlay_input_focus
        && app.input_state.picking_focus.is_none()
        && app
            .hid_provider
            .set_input_focus(app.wvr_server.as_mut(), *f)
    {
        log::debug!("Setting keyboard focus to {:?}", *f);
    }
}

pub fn interact<O>(
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
    lines: &mut Vec<PointerLine>,
) -> [Option<Haptics>; 2]
where
    O: Default,
{
    let hits = [
        interact_hand(0, overlays, app),
        interact_hand(1, overlays, app),
    ];

    for (idx, hit) in hits.iter().enumerate() {
        populate_lines(
            lines,
            &app.input_state.pointers[idx],
            hit.0,
            &app.input_state.hmd,
        );
    }

    crate::overlays::drag_item::update_position(overlays, app);

    [hits[0].1, hits[1].1]
}

fn interact_hand<O>(
    idx: usize,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) -> (Option<(PointerHit, RayHit)>, Option<Haptics>)
where
    O: Default,
{
    let mut pointer = &mut app.input_state.pointers[idx];
    let pending_haptics = pointer.pending_haptics.take();

    if !pointer.tracked {
        pointer.interaction.block_input = BlockMode::None;
        pointer.interaction.should_block_poses = false;
        pointer.interaction.kbd_block_activated = false;
    } else if !pointer.now.grab {
        pointer.interaction.grab_needs_release = false;
    }

    // already grabbing, ignore everything else
    if let Some(grab_data) = pointer.interaction.grabbed {
        let overlay = overlays.mut_by_id(grab_data.grabbed_id);
        let available = overlay
            .as_ref()
            .is_some_and(|o| o.config.active_state.is_some());
        if let Some(reason) = grab_data.end_reason(pointer, available) {
            finish_grab(idx, overlay, app, reason);
        } else if let Some(grabbed) = overlay {
            handle_grabbed(idx, grabbed, app);
        }
        return (None, pending_haptics);
    }
    if !pointer.tracked {
        return (None, pending_haptics);
    }

    let hovered_id = pointer.interaction.hovered_id.take();
    let (Some((hit, raw_hit)), haptics) = get_nearest_hit(idx, overlays, app) else {
        if let Some(wvr_server) = app.wvr_server.as_mut() {
            wvr_server.clear_dnd_focus(idx);
        }
        handle_no_hit(idx, hovered_id, overlays, app);
        return (None, pending_haptics); // no hit
    };

    let hit_is_wayvr = overlays
        .iter()
        .find(|(id, _)| *id == hit.overlay)
        .is_some_and(|(_, overlay)| overlay.config.category == OverlayCategory::WayVR);

    if hit_is_wayvr {
        app.input_state.pointers[idx].last_wvr_hit_distance = Some(raw_hit.dist);
    } else if let Some(wvr_server) = app.wvr_server.as_mut() {
        wvr_server.clear_dnd_focus(idx);
    }

    // focus change
    if let Some(hovered_id) = hovered_id
        && hovered_id != hit.overlay
        && let Some(old_hovered) = overlays.mut_by_id(hovered_id)
    {
        log::debug!("{} on_left (focus changed)", old_hovered.config.name);
        old_hovered.config.backend.on_left(app, idx);
        old_hovered.hover_pointers[idx] = false;
        if !old_hovered.hover_pointers.iter().any(|x| *x) {
            overlays.edit_overlay(hovered_id, false, app);
        }
    }

    let grabbing = &app.input_state.pointers[idx];
    let pivot = if grabbing.grab_started() {
        anchored_center(overlays, &app.anchor)
    } else {
        Vec3A::ZERO
    };

    overlays.edit_overlay(hit.overlay, true, app);
    let edit_mode = overlays.get_edit_mode();

    let Some(hovered) = overlays.mut_by_id(hit.overlay) else {
        log::warn!("Hit overlay {:?} does not exist", hit.overlay);
        return (None, pending_haptics); // no hit
    };
    pointer = &mut app.input_state.pointers[idx];
    pointer.interaction.hovered_id = Some(hit.overlay);
    hovered.hover_pointers[idx] = true;

    if let Some(state) = hovered.config.active_state.as_ref() {
        pointer.interaction.block_input = if !state.block_input {
            BlockMode::None
        } else if hovered.config.name.as_ref() == WATCH_NAME {
            // Capture only primary-click bindings while hovering the watch.
            if app.session.config.block_game_input_ignore_watch {
                BlockMode::None
            } else {
                BlockMode::PrimaryClick
            }
        } else {
            BlockMode::All
        };

        pointer.interaction.should_block_poses = state.block_input
            && app.session.config.block_poses_on_kbd_interaction
            && hovered.config.category == OverlayCategory::Keyboard
            && pointer.interaction.kbd_block_activated;
    } else {
        pointer.interaction.block_input = BlockMode::None;
        pointer.interaction.should_block_poses = false;
    }

    #[cfg(debug_assertions)]
    log::trace!("Hit: {} {:?}", hovered.config.name, hit);

    let hovered_state = hovered.config.active_state.as_mut().unwrap();

    let grab_float = pointer.now.grab_float;
    let grab_start = pointer.grab_started();

    // grab
    if grab_start && hovered_state.grabbable {
        update_focus(app, hovered.config.input_focus);
        start_grab(StartGrabParams {
            idx,
            id: hit.overlay,
            name: hovered.config.name.clone(),
            editing: hovered.config.editing,
            state: hovered_state,
            app,
            edit_mode,
            grab_float,
            pivot,
        });
        log::debug!("Hand {}: grabbed {}", hit.pointer, hovered.config.name);
        return (
            Some((hit, raw_hit)),
            Some(Haptics {
                intensity: 0.25,
                duration: 0.1,
                frequency: 0.1,
            }),
        );
    }

    handle_scroll(&hit, hovered, app);

    let mut click_haptics = None;

    // The eye tracker calibrates from clicks: the user looks at what they click. Its gaze starts between the eyes
    let target_in_head = app
        .input_state
        .hmd
        .inverse()
        .transform_point3a(raw_hit.global_pos)
        - app.input_state.eye_center;

    // click / release
    let pointer = &mut app.input_state.pointers[hit.pointer];
    if pointer.now.any_click() && !pointer.before.any_click() {
        crate::eye_calibration::click(target_in_head);
        pointer.interaction.clicked_id = Some(hit.overlay);
        if hovered.config.category == OverlayCategory::Keyboard {
            pointer.interaction.kbd_block_activated = true;
        }
        update_focus(app, hovered.config.input_focus);
        hovered.config.backend.on_pointer(app, &hit, true);

        if hovered.config.name.as_ref() == KEYBOARD_NAME {
            click_haptics = Some(Haptics {
                intensity: 0.08,
                duration: 0.03,
                frequency: 8.0,
            });
        }
    } else if !pointer.now.any_click() && pointer.before.any_click() {
        // send release event to overlay that was originally clicked
        if let Some(clicked_id) = pointer.interaction.clicked_id.take() {
            if let Some(clicked) = overlays.mut_by_id(clicked_id) {
                clicked.config.backend.on_pointer(app, &hit, false);
            }
        } else {
            hovered.config.backend.on_pointer(app, &hit, false);
        }
    }

    (
        Some((hit, raw_hit)),
        haptics.or(click_haptics).or(pending_haptics),
    )
}

fn handle_no_hit<O>(
    pointer_idx: usize,
    hovered_id: Option<OverlayID>,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) {
    if let Some(hovered_id) = hovered_id
        && let Some(hovered) = overlays.mut_by_id(hovered_id)
    {
        log::debug!("{} on_left (no hit)", hovered.config.name);
        hovered.config.backend.on_left(app, pointer_idx);
        hovered.hover_pointers[pointer_idx] = false;
        if !hovered.hover_pointers.iter().any(|x| *x) {
            overlays.edit_overlay(hovered_id, false, app);
        }
    }

    let pointer = &mut app.input_state.pointers[pointer_idx];
    pointer.interaction.block_input = BlockMode::None;
    pointer.interaction.should_block_poses = false;
    pointer.interaction.kbd_block_activated = false;

    // in case click released while not aiming at anything
    // send release event to overlay that was originally clicked
    if !pointer.now.any_click()
        && pointer.before.any_click()
        && let Some(clicked_id) = pointer.interaction.clicked_id.take()
        && let Some(clicked) = overlays.mut_by_id(clicked_id)
    {
        let hit = PointerHit {
            pointer: pointer.idx,
            overlay: clicked_id,
            mode: pointer.interaction.mode,
            ..Default::default()
        };
        clicked.config.backend.on_pointer(app, &hit, false);
    }
}

fn handle_scroll<O>(hit: &PointerHit, hovered: &mut OverlayWindowData<O>, app: &mut AppState) {
    let pointer = &mut app.input_state.pointers[hit.pointer];
    if pointer.now.scroll_x.abs() <= 0.1 && pointer.now.scroll_y.abs() <= 0.1 {
        return;
    }

    let config = &app.session.config;
    let scroll_factor = 90.0 * app.delta_time;

    let scroll_x = pointer.now.scroll_x
        * scroll_factor
        * config.scroll_speed
        * if config.invert_scroll_direction_x {
            -1.0
        } else {
            1.0
        };
    let scroll_y = pointer.now.scroll_y
        * scroll_factor
        * config.scroll_speed
        * if config.invert_scroll_direction_x {
            -1.0
        } else {
            1.0
        };

    if app.input_state.pointers[1 - hit.pointer]
        .interaction
        .grabbed
        .is_some_and(|x| x.grabbed_id == hit.overlay)
    {
        let can_curve = hovered
            .frame_meta()
            .is_some_and(|e| e.extent[0] >= e.extent[1]);

        // re-borrow
        let hovered_state = hovered.config.active_state.as_mut().unwrap();
        if can_curve {
            let cur = hovered_state.curvature.unwrap_or(0.0);
            let new = scroll_y.mul_add(-0.01, cur).min(0.5);
            if new <= f32::EPSILON {
                hovered_state.curvature = None;
            } else {
                hovered_state.curvature = Some(new);
            }
        } else {
            hovered_state.curvature = None;
        }
    } else {
        hovered.config.backend.on_scroll(
            app,
            hit,
            WheelDelta {
                x: scroll_x,
                y: scroll_y,
            },
        );
    }
}

fn get_nearest_hit<O>(
    pointer_idx: usize,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) -> (Option<(PointerHit, RayHit)>, Option<Haptics>)
where
    O: Default,
{
    let pointer = &mut app.input_state.pointers[pointer_idx];
    if !pointer.tracked {
        return (None, None);
    }

    let ray_origin = pointer.pose;
    let mode = pointer.interaction.mode;
    let edit_mode = overlays.get_edit_mode();

    let mut hits: SmallVec<[RayHit; 8]> = smallvec!();

    for (id, overlay) in overlays.iter() {
        let Some(overlay_state) = overlay.config.active_state.as_ref() else {
            continue;
        };
        if (!overlay_state.interactable || overlay_state.alpha < 0.025) && !edit_mode {
            continue;
        }

        if let Some(hit) = ray_test(
            &ray_origin,
            id,
            &overlay.config.surface_transform(overlay_state.transform),
            overlay_state.curvature.as_ref(),
        ) && hit.dist.is_finite()
        {
            hits.push(hit);
        }
    }

    hits.sort_by(|a, b| a.dist.total_cmp(&b.dist));

    for hit in hits {
        let overlay = overlays.mut_by_id(hit.overlay).unwrap(); // safe because we just got the id from the overlay

        let Some(uv) = overlay
            .config
            .backend
            .as_mut()
            .get_interaction_transform()
            .map(|a| a.transform_point2(hit.local_pos))
        else {
            continue;
        };

        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) && !overlay.config.resizing {
            continue;
        }

        let pointer_hit = PointerHit {
            pointer: pointer_idx,
            overlay: hit.overlay,
            mode,
            uv,
        };

        let result = overlay.config.backend.on_hover(app, &pointer_hit);
        if result.consume || overlay.config.editing {
            return (Some((pointer_hit, hit)), result.haptics);
        }
    }

    (None, None)
}

struct StartGrabParams<'a> {
    idx: usize,
    id: OverlayID,
    name: Arc<str>,
    editing: bool,
    state: &'a mut OverlayWindowState,
    app: &'a mut AppState,
    edit_mode: bool,
    grab_float: bool,
    pivot: Vec3A,
}

/// Center of the anchored overlays that show, in anchor space
/// Rotation (upright along `up`) about `pivot` that makes the point at local offset `to_point` face `eye`
fn face_about_pivot(
    pivot: Vec3A,
    to_point: Vec3A,
    eye: Vec3A,
    up: Vec3A,
    snap_angle: f32,
) -> Option<Mat3A> {
    // solve in a frame whose Y is `up`: R⁻¹·(eye − pivot) = to_point + λ·Z with λ > 0
    let up = up.normalize();
    let side = up.any_orthonormal_vector();
    let frame = Mat3A::from_cols(side, up, side.cross(up));
    let v = frame.transpose() * (eye - pivot);
    let a = to_point;
    let disc = a.z * a.z - a.length_squared() + v.length_squared();
    if disc < 0.0 {
        return None;
    }
    let w = a + (-a.z + disc.sqrt()) * Vec3A::Z;
    if w.z <= 0.0 {
        return None;
    }
    // pitch first (about X) so w's height matches v's, then yaw (about Y) for the rest
    let r = w.y.hypot(w.z);
    if v.y.abs() > r {
        return None;
    }
    let phi = w.z.atan2(w.y);
    let base = (v.y / r).acos();
    let (p1, p2) = (base - phi, -base - phi);
    let wrap = |x: f32| (x + PI).rem_euclid(2.0 * PI) - PI;
    let (p1, p2) = (wrap(p1), wrap(p2));
    let mut pitch = if p1.abs() < p2.abs() { p1 } else { p2 };
    let u = Mat3A::from_rotation_x(pitch) * w;
    let yaw = v.x.atan2(v.z) - u.x.atan2(u.z);
    if snap_angle > f32::EPSILON {
        let step = snap_angle.to_radians();
        pitch = (pitch / step).round() * step;
    }
    Some(frame * Mat3A::from_rotation_y(yaw) * Mat3A::from_rotation_x(pitch))
}

fn anchored_center<O>(overlays: &OverlayWindowManager<O>, anchor: &Affine3A) -> Vec3A
where
    O: Default,
{
    let (sum, count) = overlays
        .iter()
        .filter(|(_, o)| o.config.name != *ANCHOR_NAME)
        .filter_map(|(_, o)| o.config.active_state.as_ref())
        .filter(|state| matches!(state.positioning, Positioning::Anchored) && state.alpha > 0.05)
        .fold((Vec3A::ZERO, 0), |(sum, n), state| {
            (sum + state.transform.translation, n + 1)
        });
    if count == 0 {
        return Vec3A::ZERO;
    }
    anchor.inverse().transform_point3a(sum / count as f32)
}

fn start_grab(par: StartGrabParams) {
    let (app, id, state) = (par.app, par.id, par.state);
    if app.panel_drag.is_some() {
        return;
    }

    let anchor_grabbed = app.input_state.is_grabbing_anchor();
    let pointer = &mut app.input_state.pointers[par.idx];

    // Grab anchor if:
    // - grabbed overlay is Anchored
    // - not in editmode
    // - not using grab_float
    // - grabbing with one hand. (grabbing with the 2nd hand will grab the individual overlay instead)
    let grab_anchor = !par.edit_mode
        && !par.grab_float
        && !anchor_grabbed
        && matches!(state.positioning, Positioning::Anchored)
        && !(app.session.config.middle_grabs_single
            && pointer.interaction.mode == PointerMode::Middle);

    let relative_grab_transform = if grab_anchor {
        app.anchor * Affine3A::from_translation(par.pivot.into())
    } else {
        state.transform
    };

    let offset = pointer.pose.inverse() * relative_grab_transform;

    pointer.interaction.grabbed = Some(GrabData {
        offset,
        grabbed_id: id,
        grab_anchor,
        handsfree: pointer.handsfree,
        pivot: par.pivot,
    });
    if grab_anchor {
        log::info!("Hand {}: grabbed set anchor", par.idx);
    }

    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
        OverlaySelector::Id(id),
        Box::new({
            let pos = state.positioning;
            let name = par.name.clone();
            move |app, o| {
                let _ = o
                    .backend
                    .notify(
                        app,
                        OverlayEventData::OverlayGrabbed {
                            name,
                            pos,
                            editing: par.editing,
                        },
                    )
                    .inspect_err(|e| log::warn!("Error during Notify OverlayGrabbed: {e:?}"));
            }
        }),
    )));

    // Show anchor
    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
        OverlaySelector::Name(ANCHOR_NAME.clone()),
        Box::new(|app, o| {
            o.activate(app, true);
        }),
    )));

    if let Some(hand) = pointer.hand()
        && !app.session.config.hide_grab_help
        && !pointer.handsfree
    {
        let pos = state.positioning;
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(GRAB_HELP_NAME.clone()),
            Box::new(move |app, o| {
                let _ = o
                    .backend
                    .notify(
                        app,
                        OverlayEventData::OverlayGrabbed {
                            name: par.name,
                            pos,
                            editing: par.editing,
                        },
                    )
                    .inspect_err(|e| log::warn!("Error during Notify OverlayGrabbed: {e:?}"));

                o.default_state.positioning = Positioning::FollowHand { hand, lerp: 0.1 };
                o.default_state.align_to_hmd = true;
                o.activate(app, true);
            }),
        )));
    }
}

fn handle_scale(transform: &mut Affine3A, scroll_y: f32) {
    let cur_scale = transform.x_axis.length();
    if cur_scale < 0.1 && scroll_y > 0.0 {
        return;
    }
    if cur_scale > 20. && scroll_y < 0.0 {
        return;
    }

    transform.matrix3 = transform
        .matrix3
        .mul_scalar(0.025f32.mul_add(-scroll_y, 1.0));
}

fn handle_grabbed<O>(idx: usize, overlay: &mut OverlayWindowData<O>, app: &mut AppState)
where
    O: Default,
{
    let pointer = &mut app.input_state.pointers[idx];
    let Some(grab_data) = pointer.interaction.grabbed.as_mut() else {
        log::error!("Grabbed overlay does not exist");
        return;
    };
    let grab_anchor = grab_data.grab_anchor;

    let Some(overlay_state) = overlay.config.active_state.as_mut() else {
        return;
    };

    let scroll_factor = 90.0 * app.delta_time;

    if grab_anchor {
        let pivot_local = Affine3A::from_translation(grab_data.pivot.into());
        let mut pivot = app.anchor * pivot_local;
        if pointer.now.any_click() {
            pointer.interaction.mode = PointerMode::Special;
            let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0) * 0.2 + 0.4;
            handle_scale(&mut pivot, pointer.now.scroll_y * grab_dist * scroll_factor);
            handle_scale(
                &mut grab_data.offset,
                pointer.now.scroll_y * grab_dist * scroll_factor,
            );
        } else if app.session.config.allow_sliding && pointer.now.scroll_y.is_finite() {
            // single grab push/pull
            let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0);
            grab_data.offset.translation.z -=
                pointer.now.scroll_y * scroll_factor * 0.02 * grab_dist;
            grab_data.offset.translation.z = grab_data.offset.translation.z.min(-0.05);
        }
        if pointer.now.click_right || pointer.now.click_modifier_right {
            pivot = pointer.pose * grab_data.offset;
        } else {
            pivot.translation = pointer.pose.transform_point3a(grab_data.offset.translation);
            let scale = scalar_scale(&pivot);
            let hmd = &app.input_state.hmd;
            // lying on the side: hmd up becomes up, as in realign
            let up = if hmd.x_axis.dot(Vec3A::Y).abs() > 0.2 || hmd.z_axis.dot(Vec3A::Y).abs() > 0.9
            {
                hmd.y_axis
            } else {
                Vec3A::Y
            };
            if let Some(rotation) = face_about_pivot(
                pivot.translation,
                -grab_data.pivot * scale,
                hmd.translation,
                up,
                app.session.config.snap_angle_deg,
            ) {
                pivot.matrix3 = rotation.mul_scalar(scale);
            }
        }
        app.anchor = pivot * pivot_local.inverse();
    } else {
        // single grab resize
        if pointer.now.any_click() {
            pointer.interaction.mode = PointerMode::Special;
            let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0) * 0.2 + 0.4;
            handle_scale(
                &mut overlay_state.transform,
                pointer.now.scroll_y * grab_dist * scroll_factor,
            );
            handle_scale(
                &mut grab_data.offset,
                pointer.now.scroll_y * grab_dist * scroll_factor,
            );
        } else if app.session.config.allow_sliding && pointer.now.scroll_y.is_finite() {
            // single grab push/pull
            let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0);
            grab_data.offset.translation.z -=
                pointer.now.scroll_y * scroll_factor * 0.02 * grab_dist;
            grab_data.offset.translation.z = grab_data.offset.translation.z.min(-0.05);
        }
        if pointer.now.click_right || pointer.now.click_modifier_right {
            overlay_state.transform = pointer.pose * grab_data.offset;
        } else {
            let scale = scalar_scale(&overlay_state.transform);
            overlay_state.transform.translation =
                pointer.pose.transform_point3a(grab_data.offset.translation);
            realign(
                &mut overlay_state.transform,
                &app.input_state.hmd,
                scale,
                app.session.config.snap_angle_deg,
            );
        }
        overlay.config.pause_movement = true;
        overlay.config.dirty = true;
    }
}

fn finish_grab<O>(
    idx: usize,
    overlay: Option<&mut OverlayWindowData<O>>,
    app: &mut AppState,
    reason: GrabEnd,
) {
    let pointer = &mut app.input_state.pointers[idx];
    let Some(grab) = pointer.interaction.grabbed.take() else {
        return;
    };
    pointer.interaction.grab_needs_release = reason != GrabEnd::Released;
    let releasing_hand = pointer.hand();
    let another_individual_grab = app.input_state.pointers.iter().any(|pointer| {
        pointer
            .interaction
            .grabbed
            .is_some_and(|other| other.grabbed_id == grab.grabbed_id && !other.grab_anchor)
    });
    if !grab.grab_anchor
        && !another_individual_grab
        && let Some(overlay) = overlay
    {
        if reason == GrabEnd::Released && &*overlay.config.name == WATCH_NAME {
            // watch special: when dropped, follow the hand that wasn't grabbing
            if let Some(overlay_state) = overlay.config.active_state.as_mut() {
                let align_to_hmd = overlay_state.align_to_hmd;
                overlay_state.positioning = match overlay_state.positioning {
                    Positioning::FollowHand { hand, lerp } => match releasing_hand {
                        Some(LeftRight::Left) => Positioning::FollowHand {
                            hand: LeftRight::Right,
                            lerp,
                        },
                        Some(LeftRight::Right) => Positioning::FollowHand {
                            hand: LeftRight::Left,
                            lerp,
                        },
                        _ => Positioning::FollowHand { hand, lerp },
                    },
                    x => x,
                };
                overlay_state.align_to_hmd = align_to_hmd;
            }
        } else if &*overlay.config.name != WATCH_NAME
            && overlay.config.global
            && let Some(active_state) = overlay.config.active_state.as_ref()
        {
            let cur_scale = overlay.config.default_state.transform.x_axis.length();
            let tgt_scale = active_state.transform.x_axis.length();
            let mat = &mut overlay.config.default_state.transform.matrix3;
            *mat = mat.mul_scalar(tgt_scale / cur_scale);
        }
        overlay.config.pause_movement = false;
        if let Some(overlay_state) = overlay.config.active_state.as_mut() {
            window::save_transform(overlay_state, app);
        }
    }
    crate::frame_shell::layout_changed();
    if !app
        .input_state
        .pointers
        .iter()
        .any(|pointer| pointer.interaction.grabbed.is_some())
    {
        // Hide anchor
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(ANCHOR_NAME.clone()),
            Box::new(|_app, o| {
                o.deactivate();
            }),
        )));
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(GRAB_HELP_NAME.clone()),
            Box::new(|_app, o| {
                o.deactivate();
            }),
        )));
    }
    if grab.grab_anchor {
        log::info!("Hand {idx}: ended set anchor grab ({reason:?})");
    } else if reason == GrabEnd::Released {
        log::debug!("Hand {idx}: dropped {:?}", grab.grabbed_id);
    } else {
        log::info!("Hand {idx}: ended overlay grab ({reason:?})");
    }
}

fn ray_test(
    ray_origin: &Affine3A,
    overlay: OverlayID,
    overlay_pose: &Affine3A,
    curvature: Option<&f32>,
) -> Option<RayHit> {
    let (dist, local_pos) = raycast_overlay(ray_origin, overlay_pose, curvature.copied())?;

    if dist < 0.0 {
        // hit is behind us
        return None;
    }

    Some(RayHit {
        overlay,
        global_pos: ray_origin.transform_point3a(Vec3A::NEG_Z * dist),
        local_pos,
        dist,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grab_ends_on_tracking_loss_or_pointer_source_change() {
        let grab = GrabData::default();
        let mut pointer = Pointer::new(0);
        pointer.tracked = true;
        pointer.now.grab = true;
        assert_eq!(grab.end_reason(&pointer, true), None);
        assert!(pointer.grab_started());

        pointer.tracked = false;
        assert_eq!(grab.end_reason(&pointer, true), Some(GrabEnd::TrackingLost));

        // A tracked gaze pointer may take over the same slot without a gap.
        pointer.tracked = true;
        pointer.handsfree = true;
        assert_eq!(grab.end_reason(&pointer, true), Some(GrabEnd::InputChanged));
        pointer.interaction.grab_needs_release = true;
        assert!(!pointer.grab_started());

        pointer.handsfree = false;
        assert_eq!(
            grab.end_reason(&pointer, false),
            Some(GrabEnd::OverlayUnavailable)
        );

        pointer.now.grab = false;
        assert_eq!(grab.end_reason(&pointer, true), Some(GrabEnd::Released));
    }

    #[test]
    fn individual_grab_keeps_the_other_hands_anchor_ownership() {
        let mut input = InputState::new();
        input.pointers[0].interaction.grabbed = Some(GrabData {
            grab_anchor: true,
            ..Default::default()
        });
        input.pointers[1].interaction.grabbed = Some(GrabData::default());
        assert!(input.is_grabbing_anchor());
        input.pointers[0].interaction.grabbed = None;
        assert!(!input.is_grabbing_anchor());
    }
}
