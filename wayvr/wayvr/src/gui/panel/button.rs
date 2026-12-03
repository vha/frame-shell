use std::{
    cell::RefCell,
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    process::{Child, Command, Stdio},
    rc::Rc,
    str::FromStr,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::Context;
use wayvr_ipc::frame::UNLIMITED_VIRTUAL_PANELS;
use wgui::{
    components::button::ComponentButton,
    event::{
        CallbackData, CallbackMetadata, EventCallback, EventListenerKind, MouseButtonIndex,
        StyleSetRequest,
    },
    i18n::Translation,
    layout::Layout,
    log::LogErr,
    parser::{self, AttribPair, CustomAttribsInfoOwned, Fetchable, ParserState, TemplateParams},
    taffy,
    widget::EventResult,
    windowing::context_menu::{Blueprint, ContextMenu, OpenParams},
};
use wlx_common::{config::HandsfreePointer, overlays::ToastTopic, steam};

use crate::{
    RESTART, RUNNING,
    backend::{
        task::{GlobalChange, OverlayTask, PlayspaceTask, SpawnPos, TaskType, ToggleMode},
        wayvr::process::KillSignal,
    },
    gui::panel::{log_cmd_invalid_arg, log_cmd_missing_arg},
    ipc::ipc_server::queue_custom_event,
    overlays::{custom::create_custom, toast::Toast, wayvr::WvrCommand},
    state::AppState,
    subsystem::hid::VirtualKey,
    windowing::{OverlaySelector, backend::OverlayEventData, window::OverlayCategory},
};

pub const BUTTON_EVENT_SUFFIX: &[&str] = &["", "2", "3", "4", "5", "6", "7", "8", "9"];

pub(crate) fn pinned_runtime_signature(app: &AppState) -> u64 {
    let running = steam::list_running_games().unwrap_or_default();

    let mut hasher = DefaultHasher::new();
    app.session.config.pinned_games.len().hash(&mut hasher);

    for pin in &app.session.config.pinned_games {
        pin.app_id.hash(&mut hasher);

        let is_running = pin.host.as_ref().map_or_else(
            || running.iter().any(|g| g.app_id == pin.app_id),
            |host| crate::frame_shell::remote_game_running(host, &pin.app_id),
        );
        pin.host.hash(&mut hasher);
        is_running.hash(&mut hasher);
    }
    // The frame shell's PC groups and running applications
    if crate::frame_shell::EMBEDDED.load(Ordering::Relaxed) {
        crate::frame_shell::top_row_signature(app).hash(&mut hasher);
    }

    hasher.finish()
}

#[allow(clippy::type_complexity)]
pub const BUTTON_EVENTS: [(
    &str,
    EventListenerKind,
    fn(&mut CallbackData) -> bool,
    fn(&ComponentButton, &AppState) -> bool,
); 16] = [
    (
        "_press",
        EventListenerKind::MousePress,
        button_any,
        ignore_duration,
    ),
    (
        "_release",
        EventListenerKind::MouseRelease,
        button_any,
        ignore_duration,
    ),
    (
        "_press_left",
        EventListenerKind::MousePress,
        button_left,
        ignore_duration,
    ),
    (
        "_release_left",
        EventListenerKind::MouseRelease,
        button_left,
        ignore_duration,
    ),
    (
        "_press_right",
        EventListenerKind::MousePress,
        button_right,
        ignore_duration,
    ),
    (
        "_release_right",
        EventListenerKind::MouseRelease,
        button_right,
        ignore_duration,
    ),
    (
        "_press_middle",
        EventListenerKind::MousePress,
        button_middle,
        ignore_duration,
    ),
    (
        "_release_middle",
        EventListenerKind::MouseRelease,
        button_middle,
        ignore_duration,
    ),
    (
        "_short_release",
        EventListenerKind::MouseRelease,
        button_any,
        short_duration,
    ),
    (
        "_short_release_left",
        EventListenerKind::MouseRelease,
        button_left,
        short_duration,
    ),
    (
        "_short_release_right",
        EventListenerKind::MouseRelease,
        button_right,
        short_duration,
    ),
    (
        "_short_release_middle",
        EventListenerKind::MouseRelease,
        button_middle,
        short_duration,
    ),
    (
        "_long_release",
        EventListenerKind::MouseRelease,
        button_any,
        long_duration,
    ),
    (
        "_long_release_left",
        EventListenerKind::MouseRelease,
        button_left,
        long_duration,
    ),
    (
        "_long_release_right",
        EventListenerKind::MouseRelease,
        button_right,
        long_duration,
    ),
    (
        "_long_release_middle",
        EventListenerKind::MouseRelease,
        button_middle,
        long_duration,
    ),
];

const fn button_any(_: &mut CallbackData) -> bool {
    true
}

const fn button_left(data: &mut CallbackData) -> bool {
    if let CallbackMetadata::MouseButton(b) = data.metadata
        && matches!(b.index, MouseButtonIndex::Left)
    {
        true
    } else {
        false
    }
}
const fn button_right(data: &mut CallbackData) -> bool {
    if let CallbackMetadata::MouseButton(b) = data.metadata
        && matches!(b.index, MouseButtonIndex::Right)
    {
        true
    } else {
        false
    }
}
const fn button_middle(data: &mut CallbackData) -> bool {
    if let CallbackMetadata::MouseButton(b) = data.metadata
        && matches!(b.index, MouseButtonIndex::Middle)
    {
        true
    } else {
        false
    }
}

const fn ignore_duration(_btn: &ComponentButton, _app: &AppState) -> bool {
    true
}
fn long_duration(btn: &ComponentButton, app: &AppState) -> bool {
    btn.get_time_since_last_pressed().as_secs_f32() > app.session.config.long_press_duration
}
fn short_duration(btn: &ComponentButton, app: &AppState) -> bool {
    btn.get_time_since_last_pressed().as_secs_f32() < app.session.config.long_press_duration
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx + 1 >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

fn virtual_menu_cell(
    title: String,
    tooltip: Option<String>,
    press: String,
    close_on_press: bool,
) -> wgui::windowing::context_menu::Cell {
    let mut attribs = vec![AttribPair {
        attrib: "_press".into(),
        value: press.into(),
    }];
    if close_on_press {
        attribs.push(AttribPair {
            attrib: "_press2".into(),
            value: "::ContextMenuClose".into(),
        });
    }
    wgui::windowing::context_menu::Cell::Button(wgui::windowing::context_menu::Button {
        title: Translation::from_raw_text_string(title),
        tooltip: tooltip.map(Translation::from_raw_text_string),
        action_name: None,
        sprite_src_builtin: None,
        attribs,
    })
}

fn build_virtual_panel_cells(source: u32) -> Result<Vec<wgui::windowing::context_menu::Cell>, String> {
    let Some(vstate) = crate::frame_host::virtual_state(source) else {
        return Err("The PC server does not report virtual panel support.".into());
    };
    if !vstate.capabilities.supported {
        return Err(vstate
            .capabilities
            .reason
            .clone()
            .unwrap_or_else(|| "Virtual panels are unavailable on this PC.".into()));
    }
    crate::frame_shell::virtual_refresh(source);

    let mut cells = Vec::new();
    let max_panels = vstate.capabilities.max_panels as usize;
    let active = vstate.panels.len();
    if active >= max_panels {
        cells.push(virtual_menu_cell(
            format!("Panel limit reached ({active}/{max_panels})"),
            None,
            "::ContextMenuClose".into(),
            false,
        ));
    } else {
        for (label, w, h) in [
            ("Blank 1920×1080", 1920, 1080),
            ("Blank 2560×1440", 2560, 1440),
            ("Blank 1280×1440 (Portrait)", 1280, 1440),
        ] {
            cells.push(virtual_menu_cell(
                label.into(),
                None,
                format!("::FrameShellVirtualCreate {source} blank {w} {h}"),
                true,
            ));
        }
    }

    if let Some(mut targets) = crate::frame_host::virtual_targets(source) {
        if active >= max_panels {
            targets.windows.retain(|window| window.already_shared);
            targets.workspaces.retain(|workspace| workspace.already_shared);
        }
        if !targets.windows.is_empty() {
            cells.push(wgui::windowing::context_menu::Cell::Separator);
            for win in targets.windows.into_iter().take(64) {
                let raw = if !win.title.is_empty() {
                    win.title.clone()
                } else {
                    win.app_id.clone()
                };
                let kind = if win.already_shared { "Show window" } else { "Window" };
                let label = format!("{kind}: {} [{}]", truncate_label(&raw, 36), win.monitor);
                cells.push(virtual_menu_cell(
                    label,
                    Some(raw),
                    format!("::FrameShellVirtualCreate {source} window {}", win.address),
                    true,
                ));
            }
        }
        if !targets.workspaces.is_empty() {
            cells.push(wgui::windowing::context_menu::Cell::Separator);
            for ws in targets.workspaces.into_iter().take(32) {
                let kind = if ws.already_shared { "Show workspace" } else { "Workspace" };
                let label = format!("{kind} {} ({} win) [{}]", ws.name, ws.windows, ws.monitor);
                cells.push(virtual_menu_cell(
                    label,
                    None,
                    format!("::FrameShellVirtualCreate {source} workspace {}", ws.id),
                    true,
                ));
            }
        }
    }

    cells.push(wgui::windowing::context_menu::Cell::Separator);
    cells.push(virtual_menu_cell(
        "Refresh targets".into(),
        None,
        format!("::FrameShellVirtualMenu {source}"),
        false,
    ));
    Ok(cells)
}

pub(super) fn setup_custom_button<S: 'static>(
    layout: &mut Layout,
    parser_state: &ParserState,
    attribs: &CustomAttribsInfoOwned,
    context_menu: &Rc<RefCell<ContextMenu>>,
    on_custom_attribs: &parser::OnCustomAttribsFunc,
    button: Rc<ComponentButton>,
) {
    const TAG: &str = "Button";

    for (name, kind, test_button, test_duration) in &BUTTON_EVENTS {
        for suffix in BUTTON_EVENT_SUFFIX {
            let name = &format!("{name}{suffix}");
            let Some(action) = attribs.get_value(name) else {
                //if no _press2 then don't attempt _press3 etc
                break;
            };

            let mut args = action.split_whitespace();
            let Some(command) = args.next() else {
                continue;
            };

            let button = button.clone();

            let callback: EventCallback<AppState, S> = match command {
                "::ContextMenuOpen" => {
                    let Some(template_name) = args.next() else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };

                    // pass attribs with key `_context_{name}` to the context_menu template
                    let mut template_params = TemplateParams::new();
                    for AttribPair { attrib, value } in &attribs.pairs {
                        const PREFIX: &str = "_context_";
                        #[allow(clippy::manual_strip)]
                        if attrib.starts_with(PREFIX) {
                            template_params.insert_rc(attrib[PREFIX.len()..].into(), value.clone());
                        }
                    }

                    let template_name: Rc<str> = template_name.into();
                    let context_menu = context_menu.clone();
                    let on_custom_attribs = on_custom_attribs.clone();

                    Box::new({
                        move |_common, data, app, _| {
                            if !test_button(data) || !test_duration(&button, app) {
                                return Ok(EventResult::Pass);
                            }

                            let mut template_params = template_params.clone();
                            if template_name.as_ref() == "menu_burger" {
                                let hide = !crate::frame_shell::EMBEDDED.load(Ordering::Relaxed)
                                    || crate::frame_shell::virtual_supported_sources().is_empty();
                                template_params.insert(
                                    "no_virtual_panels",
                                    if hide { "1" } else { "0" },
                                );
                            }
                            context_menu.borrow_mut().open(OpenParams {
                                on_custom_attribs: Some(on_custom_attribs.clone()),
                                blueprint: Blueprint::Template {
                                    template_name: template_name.clone(),
                                    template_params,
                                },
                                position: data.metadata.get_mouse_pos_absolute().unwrap().into(), // want panic
                            });
                            Ok(EventResult::Consumed)
                        }
                    })
                }
                "::ContextMenuClose" => {
                    let context_menu = context_menu.clone();

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        context_menu.borrow_mut().close();

                        Ok(EventResult::Consumed)
                    })
                }
                "::ElementSetDisplay" => {
                    let (Some(id), Some(value)) = (args.next(), args.next()) else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };

                    let Ok(widget_id) = parser_state.data.get_widget_id(id) else {
                        let msg = format!("no element with ID \"{id}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };

                    let display = match value {
                        "none" => taffy::Display::None,
                        "flex" => taffy::Display::Flex,
                        "block" => taffy::Display::Block,
                        "grid" => taffy::Display::Grid,
                        _ => {
                            let msg = format!("unexpected \"{value}\"");
                            log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                            return;
                        }
                    };

                    Box::new(move |common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        common
                            .alterables
                            .set_style(widget_id, StyleSetRequest::Display(display));
                        Ok(EventResult::Consumed)
                    })
                }
                "::DashToggle" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::ToggleDashboard));
                    Ok(EventResult::Consumed)
                }),
                "::SetToggle" => {
                    let arg = args.next().unwrap_or_default();
                    let Ok(set_idx) = arg.parse() else {
                        let msg = format!("expected integer, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ToggleSet(set_idx)));
                        Ok(EventResult::Consumed)
                    })
                }
                "::SetSwitch" => {
                    let arg = args.next().unwrap_or_default();
                    let Ok(set_idx) = arg.parse::<i32>() else {
                        let msg = format!("expected integer, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };
                    let maybe_set = if set_idx < 0 {
                        None
                    } else {
                        Some(set_idx as usize)
                    };
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::SwitchSet(maybe_set)));
                        Ok(EventResult::Consumed)
                    })
                }
                "::OverlayReset" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ResetOverlay(
                                OverlaySelector::Name(arg.clone()),
                            )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::OverlayToggle" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::ToggleOverlay(
                                OverlaySelector::Name(arg.clone()),
                                ToggleMode::Toggle,
                            )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::OverlayToggleKeepVisibleWhenHidden" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks.enqueue(TaskType::Overlay(
                            OverlayTask::ToggleKeepVisibleWhenHidden(OverlaySelector::Name(
                                arg.clone(),
                            )),
                        ));
                        Ok(EventResult::Consumed)
                    })
                }
                "::OverlayDrop" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Drop(
                            OverlaySelector::Name(arg.clone()),
                        )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::DeleteSet" => Box::new(move |_common, data, app, _state| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::DeleteActiveSet));
                    Ok(EventResult::Consumed)
                }),
                "::AddSet" => Box::new(move |_common, data, app, _state| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks.enqueue(TaskType::Overlay(OverlayTask::AddSet));
                    Ok(EventResult::Consumed)
                }),
                "::CustomOverlayReload" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                            OverlaySelector::Name(arg.clone()),
                            Box::new(|app, owc| {
                                if !matches!(owc.category, OverlayCategory::Panel) {
                                    return;
                                }
                                let name = owc.name.clone();
                                app.tasks.enqueue(TaskType::Overlay(OverlayTask::Drop(
                                    OverlaySelector::Name(name.clone()),
                                )));
                                app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                                    OverlaySelector::Name(owc.name.clone()),
                                    SpawnPos::Spread,
                                    Box::new(move |app| {
                                        if let Some(mut owc) = create_custom(app, name) {
                                            owc.show_on_spawn = true;
                                            Some(owc)
                                        } else {
                                            None
                                        }
                                    }),
                                )));
                            }),
                        )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::WvrOverlayCloseWindow" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                            OverlaySelector::Name(arg.clone()),
                            Box::new(move |app, owc| {
                                let _ = owc
                                    .backend
                                    .notify(
                                        app,
                                        OverlayEventData::WvrCommand(WvrCommand::CloseWindow),
                                    )
                                    .log_warn("Could not close window");
                            }),
                        )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::WvrOverlayKillProcess" | "::WvrOverlayTermProcess" => {
                    let arg: Arc<str> = args.collect::<Vec<_>>().join(" ").into();
                    if arg.is_empty() {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    }

                    let signal = if command == "::WvrOverlayKillProcess" {
                        KillSignal::Kill
                    } else {
                        KillSignal::Term
                    };

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
                            OverlaySelector::Name(arg.clone()),
                            Box::new(move |app, owc| {
                                let _ = owc
                                    .backend
                                    .notify(
                                        app,
                                        OverlayEventData::WvrCommand(WvrCommand::KillProcess(
                                            signal,
                                        )),
                                    )
                                    .log_warn("Could not kill process");
                            }),
                        )));
                        Ok(EventResult::Consumed)
                    })
                }
                "::WvrPinnedLaunch" => {
                    let arg = args.next().unwrap_or_default();
                    let Ok(pin_idx) = arg.parse::<usize>() else {
                        let msg = format!("expected integer, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        let Some(pin) = app.session.config.pinned_games.get(pin_idx).cloned()
                        else {
                            return Ok(EventResult::Consumed);
                        };

                        // Games pinned from a PC start there through WiVRn
                        if let Some(host) = &pin.host {
                            if !crate::frame_shell::remote_game_running(host, &pin.app_id) {
                                crate::frame_shell::launch_remote(
                                    app,
                                    host,
                                    &pin.app_id,
                                    &pin.name,
                                );
                            }
                            return Ok(EventResult::Consumed);
                        }

                        let running = steam::list_running_games()
                            .unwrap_or_default()
                            .iter()
                            .any(|g| g.app_id == pin.app_id);

                        if running {
                            return Ok(EventResult::Consumed);
                        }

                        if let Err(e) = steam::launch(&pin.app_id) {
                            log::error!("Could not launch pinned app: {e:?}");
                            Toast::new(
                                ToastTopic::System,
                                Some(Translation::from_translation_key(
                                    "TOAST.FAILED_TO_LAUNCH_APP",
                                )),
                                Translation::from_raw_text_string(pin.name),
                            )
                            .with_timeout(3.0)
                            .with_sound(true)
                            .submit(app);
                        }

                        Ok(EventResult::Consumed)
                    })
                }
                "::WvrPinnedRemove" => {
                    let arg = args.next().unwrap_or_default();
                    let Ok(pin_idx) = arg.parse::<usize>() else {
                        let msg = format!("expected integer, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        if pin_idx >= app.session.config.pinned_games.len() {
                            return Ok(EventResult::Consumed);
                        }

                        app.session.config.pinned_games.remove(pin_idx);
                        app.session.config_dirty = true;
                        app.tasks
                            .enqueue(TaskType::Overlay(OverlayTask::GlobalChange(
                                GlobalChange::Settings,
                            )));

                        Ok(EventResult::Consumed)
                    })
                }
                "::EditToggle" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::ToggleEditMode));
                    Ok(EventResult::Consumed)
                }),
                #[cfg(feature = "wayland")]
                "::NewMirror" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    let name = crate::overlays::screen::mirror::new_mirror_name();
                    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                        OverlaySelector::Name(name.clone()),
                        SpawnPos::Spread,
                        Box::new(move |app| {
                            crate::overlays::screen::mirror::new_mirror(name, app)
                                .log_err("Could not create mirror")
                                .ok()
                        }),
                    )));
                    Ok(EventResult::Consumed)
                }),
                "::CleanupMirrors" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::CleanupOverlays(
                            OverlayCategory::Mirror,
                        )));
                    Ok(EventResult::Consumed)
                }),
                "::NewPassthru" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    let name = crate::overlays::passthrough::new_passthru_name(
                        &app.session.config.spawn_overlays,
                    );
                    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Spawn(
                        OverlaySelector::Name(name.clone()),
                        SpawnPos::Spread,
                        Box::new(move |app| {
                            Some(crate::overlays::passthrough::new_passthru(name, app))
                        }),
                    )));
                    Ok(EventResult::Consumed)
                }),
                "::CleanupPassthrus" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Overlay(OverlayTask::CleanupOverlays(
                            OverlayCategory::Passthru,
                        )));
                    Ok(EventResult::Consumed)
                }),
                "::PlayspaceReset" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks.enqueue(TaskType::Playspace(PlayspaceTask::Reset));
                    Ok(EventResult::Consumed)
                }),
                "::PlayspaceRecenter" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    app.tasks
                        .enqueue(TaskType::Playspace(PlayspaceTask::Recenter));
                    Ok(EventResult::Consumed)
                }),
                "::FrameShellScreen" => {
                    let screen = args.collect::<Vec<_>>().join(" ");
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        crate::frame_shell::toggle_screen_host(app, &screen);
                        Ok(EventResult::Consumed)
                    })
                }
                "::FrameShellStop" => {
                    // A Steam game on a PC (source number) or on the headset ("native"), "force" to kill it
                    let source = args.next().and_then(|source| source.parse::<u32>().ok());
                    let app_id = args.next().unwrap_or_default().to_owned();
                    let force = args.next() == Some("force");
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        crate::frame_shell::stop_game(source, &app_id, force);
                        Ok(EventResult::Consumed)
                    })
                }
                "::RuntimeMode" => {
                    let source = args.next().and_then(|source| source.parse::<u32>().ok());
                    let client = args.next().and_then(|id| id.parse::<u32>().ok());
                    let action = match args.next() {
                        Some("default") => wayvr_ipc::frame::ClientAction::Default,
                        Some("overlay") => wayvr_ipc::frame::ClientAction::Overlay,
                        _ => wayvr_ipc::frame::ClientAction::Automatic,
                    };
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        if let Some(client) = client {
                            crate::frame_shell::control_client(source, client, action);
                        }
                        Ok(EventResult::Consumed)
                    })
                }
                "::RuntimeFocus" => {
                    // Makes a runtime client the one shown: a PC's (its source) or the headset's own ("native")
                    let source = args.next().and_then(|source| source.parse::<u32>().ok());
                    let client = args.next().and_then(|id| id.parse::<u32>().ok());
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        if let Some(client) = client {
                            crate::frame_shell::focus_client(source, client);
                        }
                        Ok(EventResult::Consumed)
                    })
                }
                "::FrameShell" => {
                    // A command line for the WiVRn client (frame_shell::send_command)
                    let line = args.collect::<Vec<_>>().join(" ");
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        crate::frame_shell::send_command(&line);
                        Ok(EventResult::Consumed)
                    })
                }
                "::FrameShellVirtualMenu" => {
                    let chosen_source = args.next().and_then(|s| s.parse::<u32>().ok());
                    let context_menu = context_menu.clone();
                    let on_custom_attribs = on_custom_attribs.clone();
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        let pos = data
                            .metadata
                            .get_mouse_pos_absolute()
                            .map_or(wgui::windowing::context_menu::Position::Unspecified, Into::into);
                        let source = match chosen_source {
                            Some(src) => Some(src),
                            None => {
                                let sources = crate::frame_shell::virtual_supported_sources();
                                if sources.is_empty() {
                                    Toast::new(
                                        ToastTopic::System,
                                        Some(Translation::from_raw_text("Virtual panels")),
                                        Translation::from_raw_text(
                                            "No connected PC reports virtual panel support.",
                                        ),
                                    )
                                    .with_timeout(2.5)
                                    .submit(app);
                                    context_menu.borrow().close();
                                    return Ok(EventResult::Consumed);
                                }
                                if sources.len() == 1 {
                                    Some(sources[0].0)
                                } else {
                                    let cells = sources
                                        .into_iter()
                                        .map(|(src, pc_name, max_panels, count)| {
                                            let label = if max_panels == UNLIMITED_VIRTUAL_PANELS {
                                                format!("{pc_name} ({count})")
                                            } else {
                                                format!("{pc_name} ({count}/{max_panels})")
                                            };
                                            virtual_menu_cell(
                                                label,
                                                None,
                                                format!("::FrameShellVirtualMenu {src}"),
                                                false,
                                            )
                                        })
                                        .collect();
                                    context_menu.borrow_mut().open(OpenParams {
                                        on_custom_attribs: Some(on_custom_attribs.clone()),
                                        blueprint: Blueprint::Cells(cells),
                                        position: pos,
                                    });
                                    return Ok(EventResult::Consumed);
                                }
                            }
                        };
                        if let Some(source) = source {
                            match build_virtual_panel_cells(source) {
                                Ok(cells) => {
                                    context_menu.borrow_mut().open(OpenParams {
                                        on_custom_attribs: Some(on_custom_attribs.clone()),
                                        blueprint: Blueprint::Cells(cells),
                                        position: pos,
                                    });
                                }
                                Err(msg) => {
                                    Toast::new(
                                        ToastTopic::System,
                                        Some(Translation::from_raw_text("Virtual panels")),
                                        Translation::from_raw_text_string(msg),
                                    )
                                    .with_timeout(2.5)
                                    .submit(app);
                                    context_menu.borrow().close();
                                }
                            }
                        }
                        Ok(EventResult::Consumed)
                    })
                }
                "::FrameShellVirtualCreate" => {
                    let source = args.next().and_then(|s| s.parse::<u32>().ok());
                    let kind = args.next().unwrap_or_default().to_owned();
                    let arg1 = args.next().unwrap_or_default().to_owned();
                    let arg2 = args.next().unwrap_or_default().to_owned();
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        if let Some(source) = source {
                            match kind.as_str() {
                                "blank" => {
                                    if let (Ok(w), Ok(h)) =
                                        (arg1.parse::<u32>(), arg2.parse::<u32>())
                                    {
                                        crate::frame_shell::virtual_create_blank(source, w, h);
                                    }
                                }
                                "window" => {
                                    crate::frame_shell::virtual_create_window(source, &arg1);
                                }
                                "workspace" => {
                                    if let Ok(id) = arg1.parse::<i32>() {
                                        crate::frame_shell::virtual_create_workspace(source, id);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(EventResult::Consumed)
                    })
                }
                "::FrameShellVirtualClose" => {
                    let source = args.next().and_then(|s| s.parse::<u32>().ok());
                    let surface = args.next().and_then(|s| s.parse::<u32>().ok());
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        if let (Some(source), Some(surface)) = (source, surface) {
                            crate::frame_shell::virtual_close(source, surface);
                        }
                        Ok(EventResult::Consumed)
                    })
                }
                "::PlayspaceFixFloor" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    let globals = app.wgui_globals.clone();

                    let duration_secs = 5;
                    let now = Instant::now();

                    for i in 0..duration_secs {
                        let text = globals.i18n().translate_and_replace(
                            "TOAST.FIXING_FLOOR_IN_X_SECS",
                            ("{SECONDS}", &format!("{}", duration_secs - i)),
                        );
                        Toast::new(
                            ToastTopic::System,
                            Some(Translation::from_raw_text_string(text)),
                            Translation::from_translation_key("TOAST.ONE_CONTROLLER_ON_FLOOR"),
                        )
                        .with_timeout(1.0)
                        .with_lerp_amount(1.0)
                        .with_animate(false)
                        .with_sound(i == 0)
                        .submit_at(app, now + Duration::from_secs(i as _));
                    }

                    app.audio.play_sample("fix_floor");

                    let deadline = now + Duration::from_secs(duration_secs);

                    app.tasks
                        .enqueue_at(TaskType::Playspace(PlayspaceTask::FixFloor), deadline);

                    Toast::new(
                        ToastTopic::System,
                        Some(Translation::from_translation_key("DONE")),
                        Translation::from_raw_text(""),
                    )
                    .with_timeout(2.0)
                    .submit_at(app, deadline);
                    Ok(EventResult::Consumed)
                }),
                "::Shutdown" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    // Stop all running Steam games before shutting down
                    if let Ok(running) = wlx_common::steam::list_running_games() {
                        for game in running {
                            let _ = wlx_common::steam::stop(&game.app_id, false);
                        }
                    }
                    RUNNING.store(false, Ordering::Relaxed);
                    Ok(EventResult::Consumed)
                }),
                "::ShutdownDisconnect" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }

                    // Attempt to run wivrnctl disconnect before shutting down
                    let _ = std::process::Command::new("wivrnctl")
                        .arg("disconnect")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();

                    // Stop all running Steam games before shutting down
                    if let Ok(running) = wlx_common::steam::list_running_games() {
                        for game in running {
                            let _ = wlx_common::steam::stop(&game.app_id, false);
                        }
                    }
                    RUNNING.store(false, Ordering::Relaxed);
                    Ok(EventResult::Consumed)
                }),
                "::Restart" => Box::new(move |_common, data, app, _| {
                    if !test_button(data) || !test_duration(&button, app) {
                        return Ok(EventResult::Pass);
                    }
                    RUNNING.store(false, Ordering::Relaxed);
                    RESTART.store(true, Ordering::Relaxed);

                    Ok(EventResult::Consumed)
                }),
                "::HandsfreeMode" => {
                    let Some(arg) = args.next() else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };

                    let Ok(val) = HandsfreePointer::from_str(arg) else {
                        let msg = format!("expected HandsfreePointer, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        app.session.config.handsfree_pointer = val;
                        Ok(EventResult::Consumed)
                    })
                }
                "::SendKey" => {
                    let Some(arg) = args.next() else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };
                    let Ok(key) = VirtualKey::from_str(arg) else {
                        let msg = format!("expected VirtualKey, found \"{arg}\"");
                        log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        return;
                    };
                    let Some(arg) = args.next() else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };
                    let down = match arg.to_lowercase().as_str() {
                        "down" => true,
                        "up" => false,
                        _ => {
                            let msg = format!("expected \"down\" or \"up\", found \"{arg}\"");
                            log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                            return;
                        }
                    };
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        app.hid_provider
                            .send_key_routed(app.wvr_server.as_mut(), key, down);
                        Ok(EventResult::Consumed)
                    })
                }
                "::IpcSend" => {
                    let Some(event) = args.next().map(str::to_owned) else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };
                    let value = args.collect::<Vec<_>>().join(" ");
                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }
                        queue_custom_event(&event, &value);
                        Ok(EventResult::Consumed)
                    })
                }
                "::ShellExec" => {
                    let state = Rc::new(ShellButtonState {
                        button: button.clone(),
                        exec: args.fold(String::new(), |c, n| c + " " + n),
                        mut_state: RefCell::new(ShellButtonMutableState::default()),
                    });

                    layout.add_event_listener::<AppState, S>(
                        attribs.widget_id,
                        EventListenerKind::InternalStateChange,
                        Box::new({
                            let state = state.clone();
                            move |_, _, _, _| {
                                shell_on_tick(&state);
                                Ok(EventResult::Pass)
                            }
                        }),
                    );

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        let _ = shell_on_action(&state).inspect_err(|e| log::error!("{e:?}"));
                        Ok(EventResult::Consumed)
                    })
                }
                #[cfg(feature = "osc")]
                "::OscSend" => {
                    use crate::subsystem::osc::parse_osc_value;

                    let Some(address) = args.next().map(std::string::ToString::to_string) else {
                        log_cmd_missing_arg(parser_state, TAG, name, command);
                        return;
                    };

                    let mut osc_args = vec![];

                    // collect arguments specified in the initial string
                    for arg in args {
                        if let Ok(osc_arg) = parse_osc_value(arg).inspect_err(|e| {
                            let msg = format!("Could not parse OSC value \"{arg}\": {e:?}");
                            log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        }) {
                            osc_args.push(osc_arg);
                        }
                    }

                    // collect arguments from _arg<n> attributes.
                    let mut arg_index = 0;
                    while let Some(arg) = attribs.get_value(&format!("_arg{arg_index}"))
                        && let Ok(osc_arg) = parse_osc_value(arg).inspect_err(|e| {
                            let msg = format!("Could not parse OSC value \"{arg}\": {e:?}");
                            log_cmd_invalid_arg(parser_state, TAG, name, command, &msg);
                        })
                    {
                        osc_args.push(osc_arg);
                        arg_index += 1;
                    }

                    Box::new(move |_common, data, app, _| {
                        if !test_button(data) || !test_duration(&button, app) {
                            return Ok(EventResult::Pass);
                        }

                        let Some(sender) = app.osc_sender.as_mut() else {
                            log::error!("OscSend: sender is not available.");
                            return Ok(EventResult::Consumed);
                        };

                        let _ = sender
                            .send_message(address.clone(), osc_args.clone())
                            .inspect_err(|e| log::error!("OscSend: Could not send message: {e:?}"));

                        Ok(EventResult::Consumed)
                    })
                }
                // shell
                _ => return,
            };

            let id = layout.add_event_listener(attribs.widget_id, *kind, callback);
            log::debug!("Registered {action} on {:?} as {id:?}", attribs.widget_id);
        }
    }
}

#[derive(Default)]
struct ShellButtonMutableState {
    child: Option<Child>,
}

struct ShellButtonState {
    #[allow(dead_code)] // preserve lifetime of this button component
    button: Rc<ComponentButton>,
    exec: String,
    mut_state: RefCell<ShellButtonMutableState>,
}

fn shell_on_action(state: &ShellButtonState) -> anyhow::Result<()> {
    let mut mut_state = state.mut_state.borrow_mut();

    if let Some(child) = mut_state.child.as_mut()
        && matches!(child.try_wait(), Ok(None))
    {
        log::info!("ShellExec triggered while child is still running; sending SIGUSR1");
        let _ = Command::new("kill")
            .arg("-s")
            .arg("USR1")
            .arg(child.id().to_string())
            .spawn()
            .unwrap()
            .wait();

        return Ok(());
    }

    let child = Command::new("sh")
        .arg("-c")
        .arg(&state.exec)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to run shell script: '{}'", state.exec))?;

    mut_state.child = Some(child);

    Ok(())
}

fn shell_on_tick(state: &ShellButtonState) {
    let mut mut_state = state.mut_state.borrow_mut();

    let Some(child) = mut_state.child.as_mut() else {
        return;
    };

    if let Ok(Some(_)) = child.try_wait() {
        mut_state.child = None;
    }
}
