use std::{
    cell::Cell,
    collections::VecDeque,
    rc::Rc,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::Context;
use glam::{Affine3A, Mat4, Quat, Vec2, Vec3, vec3};
use wgui::{
    animation::{Animation, AnimationDuration, AnimationEasing, AnimationStartDelay},
    color::WguiColorName,
    event::StyleSetRequest,
    i18n::{I18n, Translation},
    parser::Fetchable,
    renderer_vk::text::{FontWeight, TextStyle},
    taffy::{self, prelude::length},
    widget::{
        div::WidgetDiv,
        label::{WidgetLabel, WidgetLabelParams},
        rectangle::{WidgetRectangle, WidgetRectangleParams},
        util::WLength,
    },
};
use wlx_common::{
    common::LeftRight,
    overlays::{ToastDisplayMethod, ToastTopic},
    windowing::{OverlayWindowState, Positioning},
};

use crate::{
    backend::task::{OverlayTask, SpawnPos, TaskType},
    gui::panel::{GuiPanel, NewGuiPanelParams, OnCustomIdFunc},
    state::AppState,
    windowing::{
        OverlaySelector, PIXELS_TO_METERS, Z_ORDER_TOAST,
        window::{OverlayLifetime, OverlayWindowConfig},
    },
};

pub static TOAST_NAME: LazyLock<Arc<str>> = LazyLock::new(|| "toast".into());
static TOAST_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToastId(u64);

impl ToastId {
    fn next() -> Self {
        Self(TOAST_ID_COUNTER.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone)]
pub struct ToastParams {
    pub opacity: f32,
    pub timeout: f32,
    pub lerp_amount: f32,
    pub animate: bool,
    pub sound: bool,
    pub topic: ToastTopic,
}

pub struct Toast {
    pub title: Option<Translation>,
    pub body: Translation,
    pub rows: Vec<(Arc<str>, Arc<str>)>,
    pub footer: Option<Arc<str>>,
    pub params: ToastParams,
}

#[derive(Clone)]
pub struct BakedToast {
    id: ToastId,
    title_raw: Arc<str>, // ready-to-display text
    body_raw: Arc<str>,  // ready-to-display text
    rows: Vec<(Arc<str>, Arc<str>)>,
    footer: Option<Arc<str>>,
    params: ToastParams,
}

#[derive(Default)]
pub struct ToastQueue {
    queue: VecDeque<BakedToast>,
    current: Option<BakedToast>,
    current_remaining: f32,
    /// The shown toast is paused by gaze, so its queue slot is too
    current_paused: Rc<Cell<bool>>,
}

impl ToastQueue {
    pub fn current_id(&self) -> Option<ToastId> {
        self.current.as_ref().map(|t| t.id)
    }
}

pub fn toast_enqueue(app: &mut AppState, toast: BakedToast) {
    let queue = &mut app.toast_queue;
    let params = toast.params.clone();

    // nothing currently showing, display immediately
    if queue.current.is_none() {
        queue.current = Some(toast);
        queue.current_remaining = params.timeout;
        queue
            .current
            .as_ref()
            .unwrap()
            .clone()
            .submit_at(app, Instant::now());
        return;
    }

    // if a Priority toast arrives, interrupt current one
    if params.topic == ToastTopic::Priority {
        // place current toast back to front of queue
        if let Some(current_toast) = queue.current.take() {
            let mut restored = current_toast;
            restored.params.timeout = queue.current_remaining.max(3.0);
            queue.queue.push_front(restored);
        }

        // display the priority toast
        queue.current = Some(toast);
        queue.current_remaining = params.timeout;
        queue
            .current
            .as_ref()
            .unwrap()
            .clone()
            .submit_at(app, Instant::now());
    } else {
        // queue non-priority toast
        queue.queue.push_back(toast);
    }
}

pub fn toast_tick(app: &mut AppState, delta: f32) {
    let queue = &mut app.toast_queue;

    if queue.current.is_none() {
        // no current toast, try to pop from queue
        if let Some(next_toast) = queue.queue.pop_front() {
            let params = next_toast.params.clone();
            queue.current = Some(next_toast);
            queue.current_remaining = params.timeout;
            queue
                .current
                .as_ref()
                .unwrap()
                .clone()
                .submit_at(app, Instant::now());
        }
        return;
    }

    if !queue.current_paused.get() {
        queue.current_remaining -= delta;
    }

    if queue.current_remaining <= 0.0 {
        // OverlayWindowManager handles the actual drop
        queue.current = None;
    }
}

#[allow(dead_code)]
impl Toast {
    pub const fn new(topic: ToastTopic, title: Option<Translation>, body: Translation) -> Self {
        Self {
            title,
            body,
            rows: Vec::new(),
            footer: None,
            params: ToastParams {
                opacity: 1.0,
                lerp_amount: 0.1,
                timeout: 3.0,
                animate: true,
                sound: false,
                topic,
            },
        }
    }

    pub fn with_rows<K: Into<Arc<str>>, V: Into<Arc<str>>>(
        mut self,
        rows: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.rows = rows
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    pub fn with_footer(mut self, footer: impl Into<Arc<str>>) -> Self {
        self.footer = Some(footer.into());
        self
    }

    pub const fn with_timeout(mut self, timeout: f32) -> Self {
        self.params.timeout = timeout;
        self
    }

    pub const fn with_lerp_amount(mut self, lerp: f32) -> Self {
        self.params.lerp_amount = lerp;
        self
    }

    pub const fn with_opacity(mut self, opacity: f32) -> Self {
        self.params.opacity = opacity;
        self
    }

    pub const fn with_sound(mut self, sound: bool) -> Self {
        self.params.sound = sound;
        self
    }

    pub const fn with_animate(mut self, animate: bool) -> Self {
        self.params.animate = animate;
        self
    }

    pub fn submit(self, app: &mut AppState) -> ToastId {
        let globals = app.wgui_globals.clone();
        let baked = self.build(&mut globals.i18n());
        let id = baked.id;
        toast_enqueue(app, baked);
        id
    }

    pub fn expire_now(app: &mut AppState, id: ToastId) {
        app.toast_queue.queue.retain(|toast| toast.id != id);
        Self::set_expiry(app, id, Instant::now());
    }

    /// set expiry of current toast if matches given ID
    pub fn set_expiry(app: &mut AppState, id: ToastId, until: Instant) {
        if app.toast_queue.current_id() == Some(id) {
            let now = Instant::now();
            app.toast_queue.current_remaining = until.duration_since(now).as_secs_f32().max(0.0);
            app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                OverlaySelector::Name(TOAST_NAME.clone()),
                Box::new(move |_app, overlay| overlay.set_lifetime_expiry(until)),
            )));
        }
    }

    pub fn submit_at(self, app: &mut AppState, instant: Instant) {
        let globals = app.wgui_globals.clone();
        let baked_toast = self.build(&mut globals.i18n());
        baked_toast.submit_at(app, instant);
    }

    // bake it
    pub fn build(&self, lang: &mut I18n) -> BakedToast {
        let title = if let Some(title) = &self.title {
            title.clone()
        } else {
            Translation::from_translation_key("TOAST.DEFAULT_TITLE")
        };

        BakedToast {
            id: ToastId::next(),
            title_raw: Arc::from(title.generate(lang).as_ref()),
            body_raw: Arc::from(self.body.generate(lang).as_ref()),
            rows: self.rows.clone(),
            footer: self.footer.clone(),
            params: self.params.clone(),
        }
    }

    pub fn build_raw(&self) -> BakedToast {
        BakedToast {
            id: ToastId::next(),
            title_raw: Arc::from(if let Some(title) = &self.title {
                title.text.as_ref()
            } else {
                ""
            }),
            body_raw: Arc::from(self.body.text.as_ref()),
            rows: self.rows.clone(),
            footer: self.footer.clone(),
            params: self.params.clone(),
        }
    }
}

impl BakedToast {
    pub const fn topic(&self) -> ToastTopic {
        self.params.topic
    }

    pub fn title(&self) -> &str {
        &self.title_raw
    }

    pub fn body(&self) -> &str {
        &self.body_raw
    }

    pub fn submit(self, app: &mut AppState) -> ToastId {
        let id = self.id;
        toast_enqueue(app, self);
        id
    }
    pub fn submit_at(self, app: &mut AppState, instant: Instant) {
        let selector = OverlaySelector::Name(TOAST_NAME.clone());

        if self.params.sound && app.session.config.notifications_sound_enabled {
            app.audio.play_sample("toast");
        }

        // drop any toast that was created before us.
        // (DropOverlay only drops overlays that were
        // created before current frame)
        app.tasks.enqueue_at(
            TaskType::Overlay(OverlayTask::Drop(selector.clone())),
            instant,
        );

        // CreateOverlay only creates the overlay if
        // the selector doesn't exist yet, so in case
        // multiple toasts are submitted for the same
        // frame, only the first one gets created
        app.tasks.enqueue_at(
            TaskType::Overlay(OverlayTask::Spawn(
                selector,
                SpawnPos::Fixed,
                Box::new(move |app| new_toast(self, app)),
            )),
            instant,
        );
    }
}

fn new_toast(toast: BakedToast, app: &mut AppState) -> Option<OverlayWindowConfig> {
    let current_method = app
        .session
        .toast_topics
        .get(toast.params.topic)
        .copied()
        .unwrap_or(ToastDisplayMethod::Hide);

    let (spawn_point, spawn_rotation, positioning) = match current_method {
        ToastDisplayMethod::Hide => {
            log::debug!("Not showing toast: filtered out");
            return None;
        }
        ToastDisplayMethod::Center => (
            vec3(0., -0.2, -0.5),
            Quat::IDENTITY,
            Positioning::FollowHead {
                lerp: toast.params.lerp_amount,
            },
        ),
        ToastDisplayMethod::Watch => {
            let relative_to = Positioning::FollowHand {
                hand: LeftRight::Left,
                lerp: 0.1,
            };
            (vec3(0., 0., 0.), Quat::IDENTITY, relative_to)
        }
    };

    let fade_duration =
        if toast.params.animate && toast.params.timeout > 0.5 && toast.params.timeout < 150.0 {
            0.5
        } else {
            0.0
        };

    let title = Translation::from_raw_text(&toast.title_raw);
    let body = Translation::from_raw_text(&toast.body_raw);

    let on_custom_id: OnCustomIdFunc<()> =
        Box::new(move |id, widget, _doc_params, layout, _parser_state, ()| {
            if &*id == "label_title" {
                let mut label = layout
                    .state
                    .widgets
                    .get_as::<WidgetLabel>(widget)
                    .context("toast.xml: missing element with id: label_title")?;
                let mut globals = layout.state.globals.get();
                label.set_text_simple(&mut globals, title.clone());
            }
            if &*id == "label_body" {
                let mut label = layout
                    .state
                    .widgets
                    .get_as::<WidgetLabel>(widget)
                    .context("toast.xml: missing element with id: label_body")?;
                let mut globals = layout.state.globals.get();
                label.set_text_simple(&mut globals, body.clone());
            }
            Ok(())
        });

    let mut panel = GuiPanel::new_from_template(
        app,
        "gui/toast.xml",
        (),
        NewGuiPanelParams {
            on_custom_id: Some(on_custom_id),
            ..Default::default()
        },
    )
    .inspect_err(|e| log::error!("Could not create toast: {e:?}"))
    .ok()?;

    let id_rect = panel.parser_state.get_widget_id("rect").ok()?;
    let id_rect_separator = panel.parser_state.get_widget_id("rect_separator").ok()?;
    let id_div_body = panel.parser_state.get_widget_id("div_body").ok()?;
    let id_div_rows = panel.parser_state.get_widget_id("div_rows").ok()?;
    let has_rows = !toast.rows.is_empty() || toast.footer.is_some();
    if !has_rows {
        panel
            .layout
            .alterables
            .set_style(id_div_rows, StyleSetRequest::Display(taffy::Display::None));
    } else {
        if toast.body_raw.is_empty() {
            let id_label_body = panel.parser_state.get_widget_id("label_body").ok()?;
            panel
                .layout
                .alterables
                .set_style(id_label_body, StyleSetRequest::Display(taffy::Display::None));
        }
        populate_toast_rows(&mut panel.layout, id_div_rows, &toast.rows, toast.footer.as_deref())
            .inspect_err(|e| log::error!("Could not populate toast rows: {e:?}"))
            .ok()?;
    }
    let base_border_color = panel
        .layout
        .state
        .widgets
        .get_as::<WidgetRectangle>(id_rect)?
        .get_border_color();
    let paused_border_color = WguiColorName::Tertiary.to_wgui_color();
    let mut last_progress = 1.0;
    let mut paused_border_mix = 0.0f32;
    let queue_paused = app.toast_queue.current_paused.clone();
    queue_paused.set(false);

    panel.on_lifetime_update = Some(Box::new(move |panel, update| {
        let progress = update.progress();
        if (progress - last_progress).abs() > f32::EPSILON {
            if let Some(widget) = panel.layout.state.widgets.get(id_rect_separator).cloned() {
                widget.state().data.transform = Mat4::from_scale(Vec3::new(progress, 1.0, 1.0));
                panel.layout.alterables.mark_redraw();
            }
            last_progress = progress;
        }

        queue_paused.set(update.paused && update.remaining > 0.0);
        let target_mix = if update.paused { 1.0 } else { 0.0 };
        let fade_duration = (0.25 * panel.layout.state.theme.animation_mult).max(0.001);
        let step = update.elapsed / fade_duration;
        let new_mix = if target_mix > paused_border_mix {
            (paused_border_mix + step).min(target_mix)
        } else {
            (paused_border_mix - step).max(target_mix)
        };

        if (new_mix - paused_border_mix).abs() > f32::EPSILON {
            let border_color = if new_mix <= 0.0 {
                base_border_color
            } else if new_mix >= 1.0 {
                paused_border_color
            } else {
                let globals = panel.layout.state.globals.get();
                base_border_color.lerp(&globals.palette, &paused_border_color, new_mix)
            };

            if let Some(widget) = panel.layout.state.widgets.get(id_rect).cloned()
                && let Some(mut rect) = widget.get_as::<WidgetRectangle>()
            {
                let mut common = panel.layout.common();
                rect.set_border_color(&mut common, border_color);
            }
            paused_border_mix = new_mix;
        }
    }));

    // animations
    if toast.params.animate {
        let id_div_title = panel.parser_state.get_widget_id("div_title").ok()?;
        let id_label_body = panel.parser_state.get_widget_id("label_body").ok()?;
        let id_label_title = panel.parser_state.get_widget_id("label_title").ok()?;
        let id_sprite_bell = panel.parser_state.get_widget_id("sprite_bell").ok()?;

        // rectangle opacity
        Animation::effect_rectangle_fade_in(
            id_rect,
            AnimationDuration::Seconds(0.5),
            AnimationEasing::OutQuad,
        )
        .submit_l(&mut panel.layout);

        // title animation
        Animation::effect_slide(
            id_div_title,
            AnimationDuration::Seconds(1.0),
            AnimationEasing::OutQuint,
            Vec2::new(15.0, 0.0),
        )
        .submit_l(&mut panel.layout);

        Animation::effect_label_fade_in(
            id_label_title,
            AnimationDuration::Seconds(0.5),
            AnimationEasing::OutQuad,
        )
        .submit_l(&mut panel.layout);

        Animation::effect_sprite_fade_in(
            id_sprite_bell,
            AnimationDuration::Seconds(0.5),
            AnimationEasing::OutQuad,
        )
        .submit_l(&mut panel.layout);

        // body animation
        if has_rows {
            Animation::effect_slide(
                id_div_body,
                AnimationDuration::Seconds(0.45),
                AnimationEasing::OutQuint,
                Vec2::new(15.0, 0.0),
            )
            .delayed(AnimationStartDelay::Seconds(0.08))
            .submit_l(&mut panel.layout);
        } else {
            Animation::effect_slide(
                id_label_body,
                AnimationDuration::Seconds(1.0),
                AnimationEasing::OutQuint,
                Vec2::new(15.0, 0.0),
            )
            .delayed(AnimationStartDelay::Seconds(0.3))
            .submit_l(&mut panel.layout);

            Animation::effect_label_fade_in(
                id_label_body,
                AnimationDuration::Seconds(0.5),
                AnimationEasing::OutQuint,
            )
            .delayed(AnimationStartDelay::Seconds(0.3))
            .submit_l(&mut panel.layout);
        }
    }

    panel
        .update_layout(app)
        .context("layout update failed")
        .ok()?;

    Some(OverlayWindowConfig {
        name: TOAST_NAME.clone(),
        default_state: OverlayWindowState {
            positioning,
            alpha: toast.params.opacity,
            transform: Affine3A::from_scale_rotation_translation(
                Vec3::ONE * panel.layout.content_size.x * PIXELS_TO_METERS,
                spawn_rotation,
                spawn_point,
            ),
            ..OverlayWindowState::default()
        },
        lifetime: Some(OverlayLifetime::new(
            toast.params.timeout,
            fade_duration,
            toast.params.opacity,
            true,
        )),
        global: true,
        z_order: Z_ORDER_TOAST,
        show_on_spawn: true,
        ..OverlayWindowConfig::from_backend(Box::new(panel))
    })
}

fn populate_toast_rows(
    layout: &mut wgui::layout::Layout,
    container: wgui::layout::WidgetID,
    rows: &[(Arc<str>, Arc<str>)],
    footer: Option<&str>,
) -> anyhow::Result<()> {
    for (key, desc) in rows {
        let (row_pair, _) = layout.add_child(
            container,
            WidgetDiv::create(),
            taffy::Style {
                flex_direction: taffy::FlexDirection::Row,
                align_items: Some(taffy::AlignItems::CENTER),
                gap: length(14.0_f32),
                ..Default::default()
            },
        )?;
        let (pill_pair, _) = layout.add_child(
            row_pair.id,
            WidgetRectangle::create(WidgetRectangleParams {
                color: WguiColorName::BackgroundVariant.to_wgui_color(),
                border: 1.0,
                border_color: WguiColorName::Outline.to_wgui_color(),
                round: WLength::Units(6.0),
                ..Default::default()
            }),
            taffy::Style {
                min_size: taffy::Size {
                    width: length(136.0_f32),
                    height: taffy::Dimension::auto(),
                },
                padding: taffy::Rect {
                    left: length(10.0_f32),
                    right: length(10.0_f32),
                    top: length(4.0_f32),
                    bottom: length(4.0_f32),
                },
                justify_content: Some(taffy::JustifyContent::CENTER),
                align_items: Some(taffy::AlignItems::CENTER),
                ..Default::default()
            },
        )?;
        let key_label = WidgetLabel::create(
            &mut layout.state,
            WidgetLabelParams {
                content: Translation::from_raw_text(key),
                style: TextStyle {
                    size: Some(16.0),
                    color: Some(WguiColorName::Primary.to_wgui_color()),
                    weight: Some(FontWeight::Bold),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        layout.add_child(pill_pair.id, key_label, taffy::Style::default())?;

        let desc_label = WidgetLabel::create(
            &mut layout.state,
            WidgetLabelParams {
                content: Translation::from_raw_text(desc),
                style: TextStyle {
                    size: Some(18.0),
                    color: Some(WguiColorName::OnBackground.to_wgui_color()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        layout.add_child(row_pair.id, desc_label, taffy::Style::default())?;
    }
    if let Some(footer) = footer {
        let footer_label = WidgetLabel::create(
            &mut layout.state,
            WidgetLabelParams {
                content: Translation::from_raw_text(footer),
                style: TextStyle {
                    size: Some(15.0),
                    color: Some(WguiColorName::OnBackgroundVariant.to_wgui_color()),
                    wrap: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        layout.add_child(
            container,
            footer_label,
            taffy::Style {
                padding: taffy::Rect {
                    top: length(4.0_f32),
                    ..taffy::Rect::zero()
                },
                ..Default::default()
            },
        )?;
    }
    Ok(())
}
