//! D3D12 adapter selection and rendering for egui 0.33.
//! Canvas clients may encode a desktop copy before the egui pass. Overlay
//! clients can reposition their visual before committing the current frame.
use egui_wgpu33::Renderer;
pub use egui_wgpu33::ScreenDescriptor;
use egui33::{ClippedPrimitive, TexturesDelta};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use wgpu27 as wgpu;

#[derive(Clone, Copy)]
pub enum Target {
    /// RGBA8 is required by the desktop texture. Request COPY_DST only
    /// for canvases which can use the native-size copy optimization.
    Canvas {
        minimum_side: u32,
        copy: bool,
    },
    Window,
    Overlay,
}

pub struct Presenter {
    pub surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub renderer: Renderer,
    pub failed: Arc<AtomicBool>,
    pub configured: bool,
    pub adapter_name: String,
}

pub fn instance() -> wgpu::Instance {
    let mut desc = wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..Default::default()
    };
    desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    wgpu::Instance::new(&desc)
}

impl Presenter {
    /// Prefer hardware that supports this surface. The caller supplies the
    /// device-loss notification because only it can wake the UI event loop.
    pub async fn open(
        instance: &wgpu::Instance,
        surface: wgpu::Surface<'static>,
        target: Target,
        allow_software: bool,
        on_failure: impl Fn(Option<wgpu::Error>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let on_failure = Arc::new(on_failure);
        let mut adapters = instance.enumerate_adapters(wgpu::Backends::DX12);
        adapters.sort_by_key(|a| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::Cpu => 3,
            _ => 2,
        });
        for adapter in adapters {
            let info = adapter.get_info();
            if (info.device_type == wgpu::DeviceType::Cpu && !allow_software)
                || !adapter.is_surface_supported(&surface)
            {
                continue;
            }
            let caps = surface.get_capabilities(&adapter);
            let Some(mut config) = surface.get_default_config(&adapter, 1, 1) else {
                continue;
            };
            let mut limits = wgpu::Limits::default();
            match target {
                Target::Canvas { minimum_side, copy } => {
                    limits.max_texture_dimension_2d = adapter.limits().max_texture_dimension_2d;
                    if limits.max_texture_dimension_2d < minimum_side
                        || !caps.formats.contains(&wgpu::TextureFormat::Rgba8Unorm)
                    {
                        continue;
                    }
                    config.format = wgpu::TextureFormat::Rgba8Unorm;
                    if copy && caps.usages.contains(wgpu::TextureUsages::COPY_DST) {
                        config.usage |= wgpu::TextureUsages::COPY_DST;
                    }
                }
                Target::Window | Target::Overlay => {
                    let Some(&format) = caps.formats.iter().find(|f| {
                        matches!(
                            f,
                            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                        )
                    }) else {
                        continue;
                    };
                    config.format = format;
                    config.alpha_mode = if matches!(target, Target::Overlay) {
                        wgpu::CompositeAlphaMode::PreMultiplied
                    } else {
                        wgpu::CompositeAlphaMode::Opaque
                    };
                    if !caps.alpha_modes.contains(&config.alpha_mode) {
                        continue;
                    }
                }
            }
            config.desired_maximum_frame_latency = 1;
            if matches!(target, Target::Overlay) {
                config.present_mode = wgpu::PresentMode::Fifo;
            } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
                config.present_mode = wgpu::PresentMode::Mailbox;
            }
            let Ok((device, queue)) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    required_limits: limits,
                    ..Default::default()
                })
                .await
            else {
                continue;
            };
            let failed = Arc::new(AtomicBool::new(false));
            let flag = failed.clone();
            let lost = on_failure.clone();
            device.set_device_lost_callback(move |_, _| {
                flag.store(true, Ordering::Release);
                lost(None);
            });
            let flag = failed.clone();
            let error = on_failure.clone();
            device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
                flag.store(true, Ordering::Release);
                error(Some(err));
            }));
            let renderer = Renderer::new(&device, config.format, Default::default());
            return Some(Self {
                surface,
                config,
                device,
                queue,
                renderer,
                failed,
                configured: false,
                adapter_name: info.name,
            });
        }
        None
    }

    pub fn supports(&self, size: [u32; 2]) -> bool {
        !self.failed.load(Ordering::Acquire)
            && size
                .into_iter()
                .all(|n| n > 0 && n <= self.device.limits().max_texture_dimension_2d)
    }
    pub fn needs_configure(&self, size: [u32; 2]) -> bool {
        !self.configured || [self.config.width, self.config.height] != size
    }
    pub fn configure(&mut self, size: [u32; 2]) {
        [self.config.width, self.config.height] = size;
        self.surface.configure(&self.device, &self.config);
        self.configured = true;
    }
    pub fn upload(&mut self, delta: &TexturesDelta) {
        for (id, update) in &delta.set {
            self.renderer
                .update_texture(&self.device, &self.queue, *id, update);
        }
    }
    pub fn free(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.renderer.free_texture(id);
        }
    }
    pub fn present(
        &mut self,
        frame: wgpu::SurfaceTexture,
        mut encoder: wgpu::CommandEncoder,
        screen: ScreenDescriptor,
        shapes: &[ClippedPrimitive],
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        let commands =
            self.renderer
                .update_buffers(&self.device, &self.queue, &mut encoder, shapes, &screen);
        let view = frame.texture.create_view(&Default::default());
        let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        self.renderer
            .render(&mut pass.forget_lifetime(), shapes, &screen);
        self.queue
            .submit(commands.into_iter().chain([encoder.finish()]));
        self.configured = !frame.suboptimal;
        frame.present();
    }
}
