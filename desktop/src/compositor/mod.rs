//! Compositor control abstraction for dynamic headless outputs, layout, and window/workspace migration.

pub mod hyprland;
pub mod wlr_output;

use anyhow::Result;
use std::sync::{
    Arc,
    atomic::AtomicBool,
    mpsc::Sender,
};
use wayvr_ipc::frame::{UNLIMITED_VIRTUAL_PANELS, VirtualCapabilities};

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorGeometry {
    pub id: i64,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub logical_pos: (i32, i32),
    pub logical_size: (i32, i32),
    pub scale: f32,
    /// Reserved logical space on the left, top, right and bottom.
    pub reserved: [i32; 4],
    pub focused: bool,
    pub active_workspace_id: i32,
    pub active_workspace_name: String,
}

impl MonitorGeometry {
    pub fn contains(&self, [x, y]: [i32; 2]) -> bool {
        let (left, top) = self.logical_pos;
        x >= left && x < left + self.logical_size.0 && y >= top && y < top + self.logical_size.1
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub address: String,
    pub title: String,
    pub app_id: String,
    pub workspace_id: i32,
    pub workspace_name: String,
    pub monitor_id: i64,
    pub monitor_name: String,
    pub mapped: bool,
    pub hidden: bool,
    pub pos: [i32; 2],
    pub size: [u32; 2],
    pub floating: bool,
    pub fullscreen: bool,
    pub pinned: bool,
    pub focus_history_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub id: i32,
    pub name: String,
    pub monitor_name: String,
    pub windows: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositorEvent {
    ConfigReloaded,
    MonitorLayoutChanged,
    WindowOpened,
    WindowClosed {
        address: String,
    },
    WindowMoved {
        address: String,
        workspace_id: i32,
        workspace_name: String,
    },
    MonitorRemoved {
        name: String,
    },
}

pub fn normalize_window_address(addr: &str) -> String {
    let trimmed = addr.trim();
    let hex = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")).unwrap_or(trimmed);
    format!("0x{}", hex.to_ascii_lowercase())
}

pub trait CompositorBackend: Send + Sync {
    #[allow(dead_code)]
    fn name(&self) -> &'static str;
    fn session_id(&self) -> Option<&str>;
    fn list_monitors(&self) -> Result<Vec<MonitorGeometry>>;
    fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        self.list_windows_with_monitors(&self.list_monitors()?)
    }
    fn list_windows_with_monitors(&self, monitors: &[MonitorGeometry]) -> Result<Vec<WindowInfo>>;
    fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>>;
    fn create_headless_output(&self, name: &str) -> Result<()>;
    fn configure_outputs(&self, updates: &[wlr_output::OutputConfigUpdate]) -> Result<()>;
    fn remove_output(&self, name: &str) -> Result<()>;
    fn focus_output(&self, name: &str) -> Result<()>;
    fn cursor_position(&self) -> Result<[i32; 2]>;
    fn move_cursor(&self, position: [i32; 2]) -> Result<()>;
    fn move_floating_window(&self, address: &str, position: [i32; 2]) -> Result<()>;
    fn set_window_floating(&self, address: &str, floating: bool) -> Result<()>;
    fn window_border(&self) -> Result<u32>;
    fn move_window_to_workspace(&self, address: &str, workspace_target: &str) -> Result<()>;
    fn move_workspace_to_output(&self, workspace_id: i32, output: &str) -> Result<()>;
    fn subscribe_events(&self, tx: Sender<CompositorEvent>, stop: Arc<AtomicBool>) -> Result<()>;
}

/// Detects the active compositor and verifies virtual-panel prerequisites.
pub fn detect() -> (Option<Arc<dyn CompositorBackend>>, VirtualCapabilities) {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let is_hyprland = desktop
        .split(':')
        .any(|entry| entry.eq_ignore_ascii_case("Hyprland"))
        || std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();

    if !is_hyprland {
        let name = if desktop.is_empty() {
            "unknown"
        } else {
            desktop.as_str()
        };
        return (
            None,
            VirtualCapabilities {
                focus_panel: false,
                resize_panel: false,
                window_follow: false,
                detach_panel: false,
                restore_panel: false,
                supported: false,
                compositor: name.to_ascii_lowercase(),
                reason: Some("Virtual panels currently require Hyprland.".into()),
                max_panels: 0,
            },
        );
    }

    let backend = match hyprland::HyprlandBackend::from_env() {
        Ok(backend) => backend,
        Err(err) => {
            return (
                None,
                VirtualCapabilities {
                    focus_panel: false,
                    resize_panel: false,
                    window_follow: false,
                    detach_panel: false,
                    restore_panel: false,
                    supported: false,
                    compositor: "hyprland".into(),
                    reason: Some(format!("Hyprland IPC socket unavailable: {err:#}")),
                    max_panels: 0,
                },
            );
        }
    };

    if let Err(err) = backend.list_monitors() {
        return (
            None,
            VirtualCapabilities {
                focus_panel: false,
                resize_panel: false,
                window_follow: false,
                detach_panel: false,
                restore_panel: false,
                supported: false,
                compositor: "hyprland".into(),
                reason: Some(format!("Cannot query Hyprland IPC socket: {err:#}")),
                max_panels: 0,
            },
        );
    }

    if !crate::wayland_capture::supports_ext_image_copy_capture() {
        return (
            None,
            VirtualCapabilities {
                focus_panel: false,
                resize_panel: false,
                window_follow: false,
                detach_panel: false,
                restore_panel: false,
                supported: false,
                compositor: "hyprland".into(),
                reason: Some(
                    "Wayland compositor does not advertise ext-image-copy-capture-v1.".into(),
                ),
                max_panels: 0,
            },
        );
    }

    if !wlr_output::supports_wlr_output_management() {
        return (
            None,
            VirtualCapabilities {
                focus_panel: false,
                resize_panel: false,
                window_follow: false,
                detach_panel: false,
                restore_panel: false,
                supported: false,
                compositor: "hyprland".into(),
                reason: Some(
                    "Wayland compositor does not advertise zwlr_output_manager_v1.".into(),
                ),
                max_panels: 0,
            },
        );
    }

    (
        Some(Arc::new(backend)),
        VirtualCapabilities {
            focus_panel: true,
            resize_panel: true,
            window_follow: true,
            detach_panel: true,
            restore_panel: true,
            supported: true,
            compositor: "hyprland".into(),
            reason: None,
            max_panels: UNLIMITED_VIRTUAL_PANELS,
        },
    )
}
