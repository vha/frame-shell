use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    sync::Arc,
};

use wayvr_ipc::frame::{ShellMessage, VirtualPanelRestore, VirtualState};
use wlx_common::{config::SavedVirtualPanel, windowing::OverlayWindowState};

use super::{AStrMapExt, OverlayID, OverlayWindowManager, OverlayWindowSet};
use crate::{
    frame_host::{self, VirtualPanelEvent},
    frame_shell::mark_layout_save_pending,
    state::AppState,
};

#[derive(Default)]
pub(super) struct VirtualPanels {
    live: HashMap<Arc<str>, LivePanel>,
    attempted: HashMap<u32, HashSet<String>>,
    pending: HashMap<u32, PendingRestore>,
    manual: HashSet<u32>,
    restore_set: Option<usize>,
    current_set: Option<usize>,
    auto: bool,
    reconcile_pending: bool,
}

struct PendingRestore {
    pc: String,
    id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::{Affine3A, Vec3};
    use slotmap::SlotMap;
    use wayvr_ipc::frame::VirtualRestoreTarget;
    use wlx_common::config::SerializedWindowSet;

    #[test]
    fn saved_panel_rebinds_hidden_pose_to_a_new_surface() {
        let live = LivePanel {
            pc: "paired-pc".into(),
            panel: VirtualPanelRestore {
                id: "saved-panel".into(),
                target: VirtualRestoreTarget::Blank,
                size: [1600, 900],
                fit_to_window: None,
            },
            reference_long_edge: NonZeroU32::new(1200),
        };
        let old_name: Arc<str> = "pc-virtual-0-2147483648 FRAME-V1".into();
        let transformed = Some(Affine3A::from_translation(Vec3::new(1.0, 0.5, -2.0)));
        let pose = OverlayWindowState {
            saved_transform: transformed,
            ..Default::default()
        };
        let mut ids = SlotMap::<OverlayID, ()>::with_key();
        let id = ids.insert(());
        let mut set = OverlayWindowSet::default();
        set.hidden_overlays.arc_set(old_name.clone(), pose);
        live.save(&mut set, id, &old_name, None);

        let serialized = SerializedWindowSet {
            name: "Work".into(),
            overlays: Default::default(),
            hidden_overlays: Default::default(),
            virtual_panels: set.virtual_panels,
        };
        let data = serde_json::to_string(&serialized).unwrap();
        assert!(!data.contains(old_name.as_ref()));
        let restored: SerializedWindowSet = serde_json::from_str(&data).unwrap();
        assert_eq!(
            restored.virtual_panels[0].reference_long_edge,
            NonZeroU32::new(1200)
        );
        let mut set = OverlayWindowSet {
            virtual_panels: restored.virtual_panels,
            ..Default::default()
        };
        let name = "pc-virtual-1-2147483649 FRAME-V2".into();
        assert!(live.attach(&mut set, &name));
        assert_eq!(
            set.hidden_overlays.arc_get(&name).unwrap().saved_transform,
            transformed
        );
        assert!(set.inactive_overlays.arc_get(&name).is_none());
    }

    #[test]
    fn old_sets_load_without_virtual_panels() {
        let old: SerializedWindowSet = serde_json::from_str(r#"{"name":"Work"}"#).unwrap();
        assert!(old.virtual_panels.is_empty());
    }

    #[test]
    fn restore_waits_for_a_context_change_or_matching_completion() {
        let mut restore = VirtualPanels::default();
        restore.update_context(0, Some(0), true);
        assert!(std::mem::take(&mut restore.reconcile_pending));
        restore.update_context(0, Some(0), true);
        assert!(!restore.reconcile_pending);

        restore.attempted.entry(1).or_default().insert("panel".into());
        restore.update_context(0, None, true);
        assert!(std::mem::take(&mut restore.reconcile_pending));
        restore.update_context(0, Some(0), true);
        assert!(std::mem::take(&mut restore.reconcile_pending));
        assert!(restore.attempted[&1].contains("panel"));
        restore.update_context(1, Some(1), true);
        assert!(std::mem::take(&mut restore.reconcile_pending));
        assert!(restore.attempted.is_empty());

        restore.pending.insert(
            1,
            PendingRestore {
                pc: "pc".into(),
                id: "panel".into(),
            },
        );
        assert!(restore.finish(1, "other-panel").is_none());
        assert!(!restore.reconcile_pending);
        assert!(restore.finish(1, "panel").is_some());
        assert!(std::mem::take(&mut restore.reconcile_pending));
        assert!(restore.pending.is_empty());
    }
}

struct LivePanel {
    pc: String,
    panel: VirtualPanelRestore,
    reference_long_edge: Option<NonZeroU32>,
}

impl VirtualPanels {
    fn update_context(&mut self, set: usize, current_set: Option<usize>, auto: bool) {
        self.reconcile_pending |=
            self.restore_set != Some(set) || self.current_set != current_set || self.auto != auto;
        if self.restore_set != Some(set) {
            self.restore_set = Some(set);
            self.attempted.clear();
            self.manual.clear();
        }
        if auto && !self.auto {
            self.attempted.clear();
        }
        self.current_set = current_set;
        self.auto = auto;
    }

    fn finish(&mut self, source: u32, id: &str) -> Option<PendingRestore> {
        if self.pending.get(&source)?.id != id {
            return None;
        }
        self.reconcile_pending = true;
        self.pending.remove(&source)
    }
}

impl LivePanel {
    fn matches(&self, saved: &SavedVirtualPanel) -> bool {
        self.pc == saved.pc && self.panel.id == saved.panel.id
    }

    fn attach(&self, set: &mut OverlayWindowSet, name: &Arc<str>) -> bool {
        let Some(saved) = set.virtual_panels.iter().find(|saved| self.matches(saved)) else {
            return false;
        };
        let states = if saved.visible {
            &mut set.inactive_overlays
        } else {
            &mut set.hidden_overlays
        };
        states.arc_set(name.clone(), saved.state.clone());
        true
    }

    fn save(
        &self,
        set: &mut OverlayWindowSet,
        id: OverlayID,
        name: &str,
        active: Option<&OverlayWindowState>,
    ) {
        let visible = active.or_else(|| set.overlays.get(id));
        let state = visible.or_else(|| set.hidden_overlays.arc_get(name));
        let existing = set
            .virtual_panels
            .iter()
            .position(|saved| self.matches(saved));
        match (state, existing) {
            (Some(state), existing) => {
                let saved = SavedVirtualPanel {
                    pc: self.pc.clone(),
                    panel: self.panel.clone(),
                    state: state.clone(),
                    visible: visible.is_some(),
                    reference_long_edge: self.reference_long_edge,
                };
                if let Some(index) = existing {
                    set.virtual_panels[index] = saved;
                } else {
                    set.virtual_panels.push(saved);
                }
            }
            (None, Some(index)) => {
                set.virtual_panels.remove(index);
            }
            (None, None) => {}
        }
    }
}

impl<T> OverlayWindowManager<T> {
    /// Bind saved state to the name used by this connection before WayVR spawns the overlay.
    pub(crate) fn prepare_virtual_panel(
        &mut self,
        name: &Arc<str>,
        pc: String,
        panel: VirtualPanelRestore,
        initial_long_edge: Option<NonZeroU32>,
    ) -> (bool, bool, Option<NonZeroU32>) {
        let mut live = LivePanel {
            pc,
            panel,
            reference_long_edge: initial_long_edge,
        };
        let reference_long_edge = std::iter::once(&self.global_set)
            .chain(&self.sets)
            .flat_map(|set| &set.virtual_panels)
            .filter(|saved| live.matches(saved))
            .find_map(|saved| saved.reference_long_edge)
            .or(initial_long_edge);
        live.reference_long_edge = reference_long_edge;
        let global = live.attach(&mut self.global_set, name);
        let mut saved = global;
        if !global {
            for set in &mut self.sets {
                saved |= live.attach(set, name);
            }
        }
        self.virtual_panels.live.insert(name.clone(), live);
        mark_layout_save_pending();
        (global, !saved, reference_long_edge)
    }

    pub(crate) fn refresh_virtual_panel(&mut self, name: &str, panel: &VirtualPanelRestore) {
        if let Some(live) = self.virtual_panels.live.get_mut(name)
            && live.panel != *panel
        {
            live.panel = panel.clone();
            mark_layout_save_pending();
        }
    }

    pub(super) fn capture_virtual_panels(&mut self) {
        self.virtual_panels.reconcile_pending = true;
        for (id, overlay) in &self.overlays {
            let config = &overlay.config;
            let Some(live) = self.virtual_panels.live.get(&config.name) else {
                continue;
            };
            for (index, set) in self.sets.iter_mut().enumerate() {
                let active = (!config.global && self.current_set == Some(index))
                    .then_some(config.active_state.as_ref())
                    .flatten();
                live.save(set, id, &config.name, active);
            }
            let active = config
                .global
                .then_some(config.active_state.as_ref())
                .flatten();
            live.save(&mut self.global_set, id, &config.name, active);
        }
    }

    pub(crate) fn retire_virtual_panels(&mut self, names: &[Arc<str>]) {
        if !names.is_empty() {
            // Stash the last pose before DropImmediate removes WayVR's live set state.
            self.capture_virtual_panels();
            for name in names {
                self.virtual_panels.live.remove(name);
            }
            mark_layout_save_pending();
        }
    }

    pub(crate) fn process_virtual_panel_events(&mut self) {
        for event in frame_host::take_virtual_panel_events() {
            match event {
                VirtualPanelEvent::RestoreFinished {
                    source,
                    id,
                    restored,
                } => {
                    if let Some(pending) = self.virtual_panels.finish(source, &id) {
                        if let Some(panel) = restored {
                            self.update_saved_virtual_panel(&pending.pc, &panel);
                        } else {
                            self.forget_virtual_panel(&pending.pc, &id);
                        }
                    }
                }
                VirtualPanelEvent::Disconnected(source) => {
                    self.virtual_panels.pending.remove(&source);
                    self.virtual_panels.manual.remove(&source);
                    self.virtual_panels.attempted.remove(&source);
                    self.virtual_panels.reconcile_pending = true;
                }
                VirtualPanelEvent::Forgotten(pc, id) => {
                    self.forget_virtual_panel(&pc, &id);
                }
            }
        }
    }

    fn update_saved_virtual_panel(&mut self, pc: &str, panel: &VirtualPanelRestore) {
        let sets = self
            .sets
            .iter_mut()
            .chain(std::iter::once(&mut self.global_set));
        for saved in sets.flat_map(|set| &mut set.virtual_panels) {
            if saved.pc == pc && saved.panel.id == panel.id && saved.panel != *panel {
                saved.panel = panel.clone();
                mark_layout_save_pending();
            }
        }
    }

    fn forget_virtual_panel(&mut self, pc: &str, id: &str) {
        self.virtual_panels.reconcile_pending = true;
        self.virtual_panels
            .live
            .retain(|_, live| live.pc != pc || live.panel.id != id);
        for set in self
            .sets
            .iter_mut()
            .chain(std::iter::once(&mut self.global_set))
        {
            set.virtual_panels
                .retain(|saved| saved.pc != pc || saved.panel.id != id);
        }
        mark_layout_save_pending();
    }

    pub(super) fn request_virtual_restore(&mut self, app: &AppState, source: u32) {
        let restore = &mut self.virtual_panels;
        restore.update_context(
            self.restore_set,
            self.current_set,
            app.session.config.restore_virtual_panels,
        );
        let attempted = restore.attempted.entry(source).or_default();
        attempted.clear();
        if let Some(pending) = restore.pending.get(&source) {
            attempted.insert(pending.id.clone());
        }
        restore.manual.insert(source);
        restore.reconcile_pending = true;
    }

    pub(crate) fn take_virtual_restore_pending(&mut self, app: &AppState) -> bool {
        self.virtual_panels.update_context(
            self.restore_set,
            self.current_set,
            app.session.config.restore_virtual_panels,
        );
        std::mem::take(&mut self.virtual_panels.reconcile_pending)
    }

    pub(crate) fn restore_virtual_panels(
        &mut self,
        source: u32,
        pc: &str,
        state: &VirtualState,
    ) {
        let restore = &mut self.virtual_panels;
        let Some(set) = self
            .current_set
            .filter(|_| restore.auto || restore.manual.contains(&source))
        else {
            return;
        };
        let attempted = restore.attempted.entry(source).or_default();
        for panel in state
            .panels
            .iter()
            .filter_map(|panel| panel.restore.as_ref())
        {
            if !attempted.contains(&panel.id) {
                attempted.insert(panel.id.clone());
            }
        }
        if restore.pending.contains_key(&source) {
            return;
        }
        let next = self
            .global_set
            .virtual_panels
            .iter()
            .chain(&self.sets[set].virtual_panels)
            .filter(|saved| saved.pc == pc)
            .filter(|saved| !attempted.contains(&saved.panel.id))
            .min_by_key(|saved| !saved.visible);
        let Some(saved) = next else {
            restore.manual.remove(&source);
            return;
        };
        if !state.capabilities.restore_panel
            || state.panels.len() >= state.capabilities.max_panels as usize
        {
            if restore.manual.remove(&source) && state.capabilities.restore_panel {
                frame_host::error("This PC has reached its virtual panel limit.".into());
            }
            return;
        }
        if frame_host::send(
            source,
            &ShellMessage::RestoreVirtualPanel(saved.panel.clone()),
        ) {
            restore.pending.insert(
                source,
                PendingRestore {
                    pc: pc.to_owned(),
                    id: saved.panel.id.clone(),
                },
            );
            attempted.insert(saved.panel.id.clone());
        } else {
            restore.reconcile_pending = true;
        }
    }
}
