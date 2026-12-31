//! D3D12 presentation for egui. One device per active event thread and
//! separate swap chains, texture namespaces and command buffers per window.
use crate::composition::Composition;
use egui::{ClippedPrimitive, TexturesDelta};
use egui_wgpu::{Renderer, ScreenDescriptor};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::RefCell,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use wgpu30 as wgpu;
pub use wgpu30::SurfaceTarget;
use windows_sys::Win32::Foundation::HWND;

pub struct Graphics {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    lost: Arc<AtomicBool>,
}
thread_local! {
    static GRAPHICS: RefCell<Weak<Graphics>> = const { RefCell::new(Weak::new()) };
}

impl Graphics {
    /// Hardware is preferred. WARP is available only for an explicit test run.
    pub fn acquire(label: &'static str, allow_software: bool) -> Option<Rc<Self>> {
        catch_unwind(AssertUnwindSafe(|| Self::get(label, allow_software)))
            .ok()
            .flatten()
    }
    fn get(label: &'static str, allow_software: bool) -> Option<Rc<Self>> {
        if let Some(g) = GRAPHICS.with_borrow(Weak::upgrade)
            && !g.lost.load(Ordering::Acquire)
            && (allow_software || g.adapter.get_info().device_type != wgpu::DeviceType::Cpu)
        {
            return Some(g);
        }
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::DX12;
        desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        let instance = wgpu::Instance::new(desc);
        let mut adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12));
        adapters.sort_by_key(|a| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::Cpu => 3,
            _ => 2,
        });
        for adapter in adapters {
            let info = adapter.get_info();
            if info.device_type == wgpu::DeviceType::Cpu && !allow_software {
                continue;
            }
            let Ok((device, queue)) =
                pollster::block_on(adapter.request_device(&Default::default()))
            else {
                continue;
            };
            let lost = Arc::new(AtomicBool::new(false));
            let flag = lost.clone();
            device.set_device_lost_callback(move |_, _| flag.store(true, Ordering::Release));
            let flag = lost.clone();
            device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
                eprintln!("{label}: D3D12 error: {err}");
                flag.store(true, Ordering::Release);
            }));
            let g = Rc::new(Self {
                instance,
                adapter,
                device,
                queue,
                lost,
            });
            GRAPHICS.with_borrow_mut(|slot| *slot = Rc::downgrade(&g));
            return Some(g);
        }
        None
    }
}

pub struct Gpu {
    surface: wgpu::Surface<'static>,
    composition: Option<Composition>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    graphics: Rc<Graphics>,
    // Rust drops fields in declaration order. Retain a toolkit-owned HWND
    // until after the surface and visual have both been released.
    _owner: Option<Box<dyn HasWindowHandle>>,
    configured: bool,
    retries: crate::Retries<3>,
}

pub use crate::Frame;

impl Gpu {
    pub fn opaque(
        graphics: Rc<Graphics>,
        software_latency: u32,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
    ) -> Option<Self> {
        Self::open(graphics, None, software_latency, |g| {
            Some((g.instance.create_surface(window).ok()?, None))
        })
    }

    /// The presenter holds the toolkit window through surface teardown.
    pub fn composed(
        graphics: Rc<Graphics>,
        window: impl HasWindowHandle + 'static,
        software_latency: u32,
    ) -> Option<Self> {
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let hwnd = handle.hwnd.get() as HWND;
        // SAFETY: retain the owner passed above until after DWM detaches.
        unsafe { Self::composition(graphics, hwnd, Some(Box::new(window)), software_latency) }
    }

    /// # Safety
    /// Keep the HWND live on this thread until the presenter drops.
    pub unsafe fn composed_raw(graphics: Rc<Graphics>, hwnd: HWND) -> Option<Self> {
        // SAFETY: the caller owns the HWND for the entire presenter lifetime.
        unsafe { Self::composition(graphics, hwnd, None, 1) }
    }

    unsafe fn composition(
        graphics: Rc<Graphics>,
        hwnd: HWND,
        owner: Option<Box<dyn HasWindowHandle>>,
        software_latency: u32,
    ) -> Option<Self> {
        Self::open(graphics, owner, software_latency, |g| {
            // SAFETY: the owner outlives both the visual and the surface.
            let composition = unsafe { Composition::new(hwnd) }.ok()?;
            Some((composition.surface_30(&g.instance).ok()?, Some(composition)))
        })
    }

    fn open(
        graphics: Rc<Graphics>,
        owner: Option<Box<dyn HasWindowHandle>>,
        software_latency: u32,
        create: impl FnOnce(&Graphics) -> Option<(wgpu::Surface<'static>, Option<Composition>)>,
    ) -> Option<Self> {
        catch_unwind(AssertUnwindSafe(|| {
            let (surface, composition) = create(&graphics)?;
            let transparent = composition.is_some();
            let caps = surface.get_capabilities(&graphics.adapter);
            let mut config = surface.get_default_config(&graphics.adapter, 1, 1)?;
            // Prefer the most recent transform over a queue of stale positions.
            config.desired_maximum_frame_latency =
                if graphics.adapter.get_info().device_type == wgpu::DeviceType::Cpu {
                    software_latency.clamp(1, 2)
                } else {
                    1
                };
            if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
                config.present_mode = wgpu::PresentMode::Mailbox;
            }
            config.format = *caps.formats.iter().find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })?;
            config.alpha_mode = if transparent {
                wgpu::CompositeAlphaMode::PreMultiplied
            } else {
                wgpu::CompositeAlphaMode::Opaque
            };
            if !caps.alpha_modes.contains(&config.alpha_mode) {
                return None;
            }
            let renderer = Renderer::new(&graphics.device, config.format, Default::default());
            Some(Self {
                surface,
                composition,
                config,
                renderer,
                graphics,
                _owner: owner,
                configured: false,
                retries: Default::default(),
            })
        }))
        .ok()
        .flatten()
    }
    pub fn limit(&self) -> u32 {
        self.graphics.device.limits().max_texture_dimension_2d
    }

    pub fn paint(
        &mut self,
        size_in_pixels: [u32; 2],
        pixels_per_point: f32,
        jobs: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Frame {
        let screen = ScreenDescriptor {
            size_in_pixels,
            pixels_per_point,
        };
        let result = catch_unwind(AssertUnwindSafe(|| self.draw(screen, jobs, delta)));
        self.retries.record(
            result.ok().flatten().unwrap_or(Frame::Fallback),
            self.graphics.lost.load(Ordering::Acquire),
        )
    }

    pub fn adapter(&self) -> String {
        self.graphics.adapter.get_info().name
    }

    fn draw(
        &mut self,
        screen: ScreenDescriptor,
        jobs: &[ClippedPrimitive],
        delta: &TexturesDelta,
    ) -> Option<Frame> {
        let g = &self.graphics;
        if g.lost.load(Ordering::Acquire) {
            return None;
        }
        let [w, h] = screen.size_in_pixels;
        let limit = g.device.limits().max_texture_dimension_2d;
        if w.min(h) == 0 || w.max(h) > limit {
            return None;
        }
        if !self.configured || [self.config.width, self.config.height] != [w, h] {
            self.config.width = w;
            self.config.height = h;
            self.surface.configure(&g.device, &self.config);
            if let Some(c) = &self.composition {
                c.commit().ok()?;
            }
            self.configured = true;
        }
        for (&id, updates) in &delta.set {
            for update in updates {
                self.renderer
                    .update_texture(&g.device, &g.queue, id, update);
            }
        }
        use wgpu::CurrentSurfaceTexture as Acquired;
        let frame = match self.surface.get_current_texture() {
            Acquired::Success(frame) => Some(frame),
            Acquired::Suboptimal(frame) => {
                self.configured = false;
                Some(frame)
            }
            Acquired::Outdated => {
                self.configured = false;
                None
            }
            Acquired::Timeout | Acquired::Occluded => None,
            _ => return None,
        };
        let result = if let Some(frame) = frame {
            let mut encoder = g.device.create_command_encoder(&Default::default());
            let commands =
                self.renderer
                    .update_buffers(&g.device, &g.queue, &mut encoder, jobs, &screen);
            let view = frame.texture.create_view(&Default::default());
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            self.renderer
                .render(&mut pass.forget_lifetime(), jobs, &screen);
            g.queue
                .submit(commands.into_iter().chain([encoder.finish()]));
            g.queue.present(frame);
            Frame::Presented
        } else {
            Frame::Retry
        };
        for id in &delta.free {
            self.renderer.free_texture(id);
        }
        Some(result)
    }
}
