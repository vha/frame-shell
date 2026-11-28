use std::sync::Arc;

use glam::{Vec2, Vec3A};
use openxr as xr;
use wgui::gfx::{
    Buffer, BufferUsage, CommandBufferUsage, Scissor, Vert2Uv,
    cmd::WGfxClearMode,
    pass::WGfxPass,
    pipeline::{WGfxPipeline, WPipelineCreateInfo},
};

use crate::{
    backend::openxr::helpers,
    frame_shell::drag_edit::{PanelOutlineMode, PanelOutlineSpec},
    graphics::GpuFutures,
    state::AppState,
};

use super::{
    CompositionLayer, XrState,
    swapchain::{SwapchainOpts, WlxSwapchain, create_swapchain},
};

const EXTENT: [u32; 2] = [768, 768];
const ENTRANCE_SECS: f32 = 0.22;

pub(super) struct PanelOutline {
    buf_params: Arc<Buffer<f32>>,
    pass: WGfxPass<Vert2Uv>,
    swapchain: Option<WlxSwapchain>,
    active: Option<PanelOutlineSpec>,
}

impl PanelOutline {
    pub(super) fn new(app: &AppState) -> anyhow::Result<Self> {
        let pipeline: Arc<WGfxPipeline<Vert2Uv>> = app.gfx.create_pipeline(
            app.gfx_extras.shaders.get("vert_quad").unwrap(), // want panic
            app.gfx_extras.shaders.get("frag_panel_outline").unwrap(), // want panic
            WPipelineCreateInfo::new(app.gfx.surface_format()),
        )?;

        let buf_params = app
            .gfx
            .empty_buffer(BufferUsage::TRANSFER_DST | BufferUsage::UNIFORM_BUFFER, 8)?;
        let set0 = pipeline.buffer(0, buf_params.clone())?;
        let pass = pipeline.create_pass(
            [EXTENT[0] as f32, EXTENT[1] as f32],
            [0.0, 0.0],
            app.gfx_extras.quad_verts.clone(),
            0..4,
            0..1,
            vec![set0],
            Scissor::new([0, 0], EXTENT),
        )?;

        Ok(Self {
            buf_params,
            pass,
            swapchain: None,
            active: None,
        })
    }

    pub(super) fn update(
        &mut self,
        xr: &XrState,
        app: &AppState,
        spec: Option<PanelOutlineSpec>,
    ) -> anyhow::Result<()> {
        self.active = spec;
        if self.active.is_some() && self.swapchain.is_none() {
            self.swapchain = Some(create_swapchain(
                xr,
                app.gfx.clone(),
                EXTENT,
                1,
                SwapchainOpts::new(),
            )?);
        }
        Ok(())
    }

    pub(super) fn render(
        &mut self,
        app: &AppState,
        futures: &mut GpuFutures,
    ) -> anyhow::Result<()> {
        let (Some(spec), Some(swapchain)) = (self.active, self.swapchain.as_mut()) else {
            return Ok(());
        };
        let quad = quad_dimensions(spec.dimensions);
        let entry = (spec.elapsed / ENTRANCE_SECS).clamp(0.0, 1.0);
        let mode = match spec.mode {
            PanelOutlineMode::Ready => 0.0,
            PanelOutlineMode::Moving => 1.0,
            PanelOutlineMode::Resizing => 2.0,
            PanelOutlineMode::DetachPreview => 3.0,
        };
        let params = [
            spec.dimensions.x,
            spec.dimensions.y,
            quad.x,
            quad.y,
            spec.elapsed,
            entry,
            mode,
            spec.activity.clamp(0.0, 1.0),
        ];
        self.buf_params.write()?[0..8].copy_from_slice(&params);

        let tgt = swapchain
            .acquire_wait_image()?
            .views
            .into_iter()
            .next()
            .unwrap();
        let mut cmd_buffer = app
            .gfx
            .create_gfx_command_buffer(CommandBufferUsage::OneTimeSubmit)?;
        cmd_buffer.begin_rendering(tgt, WGfxClearMode::Clear([0.0; 4]))?;
        cmd_buffer.run_ref(&self.pass)?;
        cmd_buffer.end_rendering()?;
        futures.execute(cmd_buffer.build()?);
        Ok(())
    }

    pub(super) fn present<'a>(
        &'a mut self,
        xr: &'a XrState,
        hmd_pos: Vec3A,
    ) -> anyhow::Result<Option<(f32, CompositionLayer<'a>)>> {
        let Some(swapchain) = self.swapchain.as_mut() else {
            self.active = None;
            return Ok(None);
        };
        swapchain.ensure_image_released()?;
        let Some(spec) = self.active.take() else {
            return Ok(None);
        };
        let quad_size = quad_dimensions(spec.dimensions);
        let pose = helpers::transform_to_posef(&spec.pose);
        let layer = xr::CompositionLayerQuad::new()
            .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
            .pose(pose)
            .sub_image(swapchain.get_subimage(0))
            .eye_visibility(xr::EyeVisibility::BOTH)
            .space(&xr.stage)
            .size(xr::Extent2Df {
                width: quad_size.x,
                height: quad_size.y,
            });
        // Render directly in front of desktop overlays (+100.0) and behind toasts (+29.0) and pointer lines (0.0).
        let sort_key = (hmd_pos - spec.pose.translation).length_squared() + 99.5;
        Ok(Some((sort_key, CompositionLayer::Quad(layer))))
    }
}

fn quad_dimensions(panel: Vec2) -> Vec2 {
    let pad = (panel.x.min(panel.y) * 0.06).clamp(0.035, 0.075);
    panel + Vec2::splat(pad * 2.0)
}
