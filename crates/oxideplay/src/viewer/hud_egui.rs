//! egui HUD for the viewer: a status panel (backend, adapter,
//! triangles, fps, mode, camera) and a key-help panel, painted over
//! the blitted frame. Display-only — all input goes to the viewer.

use std::sync::Arc;

use egui::{Color32, FontId, Pos2, Rect, Vec2};

use super::{HELP, Hud};

pub struct HudUi {
    ctx: egui::Context,
    egui_winit: egui_winit::State,
    renderer: egui_wgpu::Renderer,
}

impl HudUi {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        window: &Arc<winit::window::Window>,
    ) -> Self {
        let ctx = egui::Context::default();
        let egui_winit = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let renderer =
            egui_wgpu::Renderer::new(device, format, egui_wgpu::RendererOptions::default());
        Self {
            ctx,
            egui_winit,
            renderer,
        }
    }

    /// Keep egui's view of the window (size, scale factor) current.
    pub fn on_window_event(
        &mut self,
        window: &winit::window::Window,
        event: &winit::event::WindowEvent,
    ) {
        let _ = self.egui_winit.on_window_event(window, event);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        window: &winit::window::Window,
        target: &wgpu::TextureView,
        screen: (u32, u32),
        hud: &Hud,
    ) {
        let raw = self.egui_winit.take_egui_input(window);
        let full = self.ctx.run_ui(raw, |ui| draw(ui.ctx(), hud));
        for (id, delta) in &full.textures_delta.set {
            self.renderer.update_texture(device, queue, *id, delta);
        }
        let jobs = self.ctx.tessellate(full.shapes, full.pixels_per_point);
        let desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [screen.0.max(1), screen.1.max(1)],
            pixels_per_point: full.pixels_per_point,
        };
        self.renderer
            .update_buffers(device, queue, encoder, &jobs, &desc);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("viewer-hud"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, &jobs, &desc);
        }
        for id in &full.textures_delta.free {
            self.renderer.free_texture(id);
        }
    }
}

// A static scene may only present once. Measure the read-only HUD
// before anchoring it so no second window-layout pass is needed.
fn panel<'a>(
    painter: &egui::Painter,
    bounds: Rect,
    rows: impl Iterator<Item = (&'a str, &'a str)>,
    help: bool,
) {
    let font = FontId::proportional(13.0);
    let label_font = if help {
        FontId::monospace(13.0)
    } else {
        font.clone()
    };
    let label_color = Color32::from_gray(if help { 220 } else { 180 });
    let mut labels = Vec::new();
    let mut left = 0.0_f32;
    for (key, value) in rows {
        let label = painter.layout_no_wrap(key.into(), label_font.clone(), label_color);
        left = left.max(label.size().x);
        labels.push((label, value, key == "error"));
    }
    let gap = if left == 0.0 { 0.0 } else { 12.0 };
    let available = (bounds.width() - left - gap - 16.0).max(1.0);
    let mut lines = Vec::new();
    let mut width = 0.0_f32;
    let mut height = 8.0;
    for (key, value, error) in labels {
        let color = if error {
            Color32::LIGHT_RED
        } else {
            Color32::WHITE
        };
        let mut job = egui::text::LayoutJob::simple(value.into(), font.clone(), color, available);
        job.wrap.max_rows = 1;
        let value = painter.layout_job(job);
        let row_h = key.size().y.max(value.size().y) + 3.0;
        if height + row_h + 5.0 > bounds.height() {
            break;
        }
        width = width.max(value.size().x);
        lines.push((key, value, height));
        height += row_h;
    }
    if lines.is_empty() {
        return;
    }
    let size = Vec2::new(
        (left + gap + width + 16.0).min(bounds.width()),
        height + 5.0,
    );
    let x = if help {
        bounds.right() - size.x
    } else {
        bounds.left()
    };
    let origin = Pos2::new(x, bounds.top());
    let painter = painter.with_clip_rect(bounds);
    painter.rect_filled(
        Rect::from_min_size(origin, size),
        6.0,
        Color32::from_black_alpha(180),
    );
    for (key, value, y) in lines {
        let pos = origin + Vec2::new(8.0, y);
        painter.galley(pos, key, label_color);
        painter.galley(pos + Vec2::new(left + gap, 0.0), value, Color32::WHITE);
    }
}

fn draw(ctx: &egui::Context, hud: &Hud) {
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("viewer-hud"),
    ));
    let mut bounds = ctx.content_rect().shrink(10.0);
    if !hud.visible {
        bounds.set_top(bounds.bottom() - 36.0);
        panel(
            &painter,
            bounds,
            std::iter::once(("", "H to show HUD")),
            false,
        );
        return;
    }
    // Give the status panel priority when a narrow window cannot
    // accommodate the keyboard reference beside it.
    if bounds.width() >= 605.0 {
        let mut help = bounds;
        help.set_left(bounds.right() - 300.0);
        panel(&painter, help, HELP.iter().copied(), true);
        bounds.set_right(help.left() - 10.0);
    }
    panel(
        &painter,
        bounds,
        hud.rows.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        false,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn static_model_has_a_hud_on_its_first_presentation() {
        let ctx = egui::Context::default();
        let mut hud = Hud {
            rows: vec![
                ("file".into(), "test.stl".into()),
                ("error".into(), "missing texture".into()),
            ],
            ..Hud::default()
        };
        for visible in [true, false, true] {
            hud.visible = visible;
            let frame = ctx.run_ui(Default::default(), |ui| draw(ui.ctx(), &hud));
            let meshes = ctx.tessellate(frame.shapes, frame.pixels_per_point);
            assert!(
                !meshes.is_empty(),
                "no visible content for HUD visible={visible}"
            );
        }
    }
}
