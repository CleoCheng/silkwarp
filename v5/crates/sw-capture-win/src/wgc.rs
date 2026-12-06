//! Zero-copy GPU monitor capture powered by Windows.Graphics.Capture (`WGC`).
//!
//! Used as **Tier-2 hardware fallback** whenever DXGI Desktop Duplication is unavailable
//! or frozen on an Indirect Virtual Display (e.g., UU 超级屏 / GameViewer / IddCx),
//! delivering 30–60 FPS GPU-to-GPU capture with zero CPU readback and cursor separation.

#[cfg(windows)]
pub mod win_wgc {
    use anyhow::{anyhow, Context, Result};
    use windows::{
        core::Interface,
        Graphics::{
            Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
            DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        },
        Win32::{
            Foundation::POINT,
            Graphics::{
                Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_TEXTURE2D_DESC},
                Dxgi::IDXGIDevice,
                Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY},
            },
            System::WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
                RoInitialize, RO_INIT_MULTITHREADED,
            },
        },
    };

    pub struct WgcMonitorCapture {
        _item: GraphicsCaptureItem,
        pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        pub width: u32,
        pub height: u32,
    }

    // SAFETY: WgcMonitorCapture is owned and driven exclusively by the single host capture loop.
    unsafe impl Send for WgcMonitorCapture {}

    impl WgcMonitorCapture {
        pub fn new(device: &ID3D11Device, monitor_left: i32, monitor_top: i32) -> Result<Self> {
            unsafe {
                // OK if already initialized on this thread (S_FALSE / RPC_E_CHANGED_MODE).
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            let dxgi_dev: IDXGIDevice = device
                .cast()
                .context("WGC: cast ID3D11Device -> IDXGIDevice failed")?;
            let inspectable = unsafe {
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi_dev)
                    .context("WGC: CreateDirect3D11DeviceFromDXGIDevice failed")?
            };
            let winrt_dev: IDirect3DDevice = inspectable
                .cast()
                .context("WGC: cast IInspectable -> IDirect3DDevice failed")?;

            let hmon = unsafe {
                MonitorFromPoint(
                    POINT {
                        x: monitor_left.saturating_add(8),
                        y: monitor_top.saturating_add(8),
                    },
                    MONITOR_DEFAULTTOPRIMARY,
                )
            };
            if hmon.is_invalid() {
                return Err(anyhow!("WGC: MonitorFromPoint returned null HMONITOR"));
            }

            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("WGC: IGraphicsCaptureItemInterop factory unavailable")?;
            let item: GraphicsCaptureItem = unsafe {
                interop
                    .CreateForMonitor(hmon)
                    .context("WGC: CreateForMonitor failed")?
            };
            let size = item.Size().context("WGC: item.Size() failed")?;
            if size.Width <= 0 || size.Height <= 0 {
                return Err(anyhow!(
                    "WGC: invalid capture item size {}x{}",
                    size.Width,
                    size.Height
                ));
            }

            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_dev,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .context("WGC: CreateFreeThreaded failed")?;
            let session = pool
                .CreateCaptureSession(&item)
                .context("WGC: CreateCaptureSession failed")?;
            // Exclude OS cursor from video (SilkWarp renders true 0ms native hardware HCURSOR!)
            let _ = session.SetIsCursorCaptureEnabled(false);
            // Hide yellow capture border on Windows 11+ (safely ignored on older Win10 builds)
            let _ = session.SetIsBorderRequired(false);
            session
                .StartCapture()
                .context("WGC: StartCapture failed")?;

            Ok(Self {
                _item: item,
                pool,
                session,
                width: size.Width as u32,
                height: size.Height as u32,
            })
        }

        /// Drains to the freshest queued GPU frame (minimizing latency) and returns the GPU texture
        /// along with its live dimensions `(tex, width, height)`.
        pub fn try_acquire_latest_texture(&self) -> Option<(ID3D11Texture2D, u32, u32)> {
            let mut latest_frame = None;
            while let Ok(frame) = self.pool.TryGetNextFrame() {
                latest_frame = Some(frame);
            }
            let frame = latest_frame?;
            let surface = frame.Surface().ok()?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface().ok()? };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };
            let _ = frame.Close();
            if desc.Width < 64 || desc.Height < 64 {
                return None;
            }
            Some((tex, desc.Width, desc.Height))
        }
    }

    impl Drop for WgcMonitorCapture {
        fn drop(&mut self) {
            let _ = self.session.Close();
            let _ = self.pool.Close();
        }
    }
}
