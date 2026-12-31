//! DirectComposition target shared by transparent D3D12 windows.
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDesktopDevice, IDCompositionTarget,
    IDCompositionVisual2,
};
use windows_sys::Win32::Foundation::HWND;

/// Presents a transparent surface directly to the desktop compositor. The visual and target live
/// until the swap chain has been released on the window thread.
pub struct Composition {
    device: IDCompositionDesktopDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual2,
}

impl Composition {
    /// # Safety
    /// The handle must be a live HWND owned by this thread. Drop the
    /// surface and composition target before destroying the window.
    pub unsafe fn new(handle: HWND) -> windows::core::Result<Self> {
        let hwnd = windows::Win32::Foundation::HWND(handle);
        // SAFETY: the caller holds a live HWND on its event thread. DXGI
        // supplies the visual content, so no D2D rendering device is needed.
        unsafe {
            let device: IDCompositionDesktopDevice = DCompositionCreateDevice2(None)?;
            let target = device.CreateTargetForHwnd(hwnd, true)?;
            let visual = device.CreateVisual()?;
            target.SetRoot(&visual)?;
            Ok(Self {
                device,
                _target: target,
                visual,
            })
        }
    }

    /// Move the visual without changing the window input region. Commit
    /// separately so the caller can group changes with the new swap chain.
    pub fn offset(&self, x: f32, y: f32) -> windows::core::Result<()> {
        // SAFETY: both calls are on our retained visual on the owner thread.
        unsafe {
            self.visual.SetOffsetX2(x)?;
            self.visual.SetOffsetY2(y)
        }
    }

    #[cfg(feature = "dx12-27")]
    pub fn surface_27(
        &self,
        instance: &wgpu27::Instance,
    ) -> Result<wgpu27::Surface<'static>, wgpu27::CreateSurfaceError> {
        use windows::core::Interface;
        // SAFETY: the visual is live and wgpu retains its own COM reference
        // for the entire lifetime of the surface.
        unsafe {
            instance.create_surface_unsafe(wgpu27::SurfaceTargetUnsafe::CompositionVisual(
                self.visual.as_raw(),
            ))
        }
    }

    #[cfg(feature = "dx12-30")]
    pub fn surface_30(
        &self,
        instance: &wgpu30::Instance,
    ) -> Result<wgpu30::Surface<'static>, wgpu30::CreateSurfaceError> {
        use windows::core::Interface;
        // SAFETY: the visual is live and wgpu retains its own COM reference
        // for the entire lifetime of the surface.
        unsafe {
            instance.create_surface_unsafe(wgpu30::SurfaceTargetUnsafe::CompositionVisual(
                self.visual.as_raw(),
            ))
        }
    }

    pub fn commit(&self) -> windows::core::Result<()> {
        // SAFETY: the composition device remains owned by this window.
        unsafe { self.device.Commit() }
    }
}
