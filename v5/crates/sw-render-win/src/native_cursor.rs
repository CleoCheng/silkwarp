//! True 0ms Zero-Ghosting Native Windows Hardware Cursor (`HCURSOR`) manager.
//!
//! Converts any remote `sw_proto::cursor::CursorShape` (32-bit BGRA + hotspot)
//! into an authentic Win32 `HCURSOR` via `CreateDIBSection` + `CreateIconIndirect`,
//! cached by `shape_id`. When rendered over a DXGI cursor-separated video stream,
//! the user sees the EXACT remote cursor shape moving at 0ms local hardware Hz
//! with zero double-cursor ghosting.

#[cfg(windows)]
mod win_impl {
    use std::collections::{HashMap, VecDeque};
    use sw_proto::cursor::CursorShape;
    use windows::Win32::{
        Foundation::BOOL,
        Graphics::Gdi::{
            CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        },
        UI::WindowsAndMessaging::{
            CreateIconIndirect, DestroyIcon, LoadCursorW, SetCursor, HCURSOR, HICON, ICONINFO,
            IDC_ARROW,
        },
    };

    const MAX_CACHED_CURSORS: usize = 64;

    pub struct NativeCursorManager {
        handles: HashMap<u64, HCURSOR>,
        order: VecDeque<u64>,
        active_shape_id: u64,
        visible: bool,
        fallback_arrow: HCURSOR,
    }

    impl Default for NativeCursorManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl NativeCursorManager {
        pub fn new() -> Self {
            let fallback_arrow = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
            Self {
                handles: HashMap::new(),
                order: VecDeque::new(),
                active_shape_id: 0,
                visible: true,
                fallback_arrow,
            }
        }

        pub fn register_shape(&mut self, shape: &CursorShape) -> bool {
            if self.handles.contains_key(&shape.shape_id) {
                self.active_shape_id = shape.shape_id;
                return true;
            }
            let Some(hcursor) = create_hcursor_from_bgra(shape) else {
                return false;
            };
            if self.handles.len() >= MAX_CACHED_CURSORS {
                if let Some(evict_id) = self.order.pop_front() {
                    if let Some(old) = self.handles.remove(&evict_id) {
                        unsafe {
                            let _ = DestroyIcon(HICON(old.0));
                        }
                    }
                }
            }
            self.handles.insert(shape.shape_id, hcursor);
            self.order.push_back(shape.shape_id);
            self.active_shape_id = shape.shape_id;
            true
        }

        pub fn set_state(&mut self, shape_id: u64, visible: bool) {
            if shape_id != 0 && self.handles.contains_key(&shape_id) {
                self.active_shape_id = shape_id;
            }
            self.visible = visible;
        }

        /// Applies the active remote `HCURSOR`.
        /// Never hides the cursor completely in desktop absolute-pointer mode — if the host
        /// transiently reports `visible = false` or an uncached/empty shape, keeps the crisp OS arrow visible!
        pub fn apply_to_os(&self) {
            unsafe {
                let cursor = if self.visible {
                    self.handles
                        .get(&self.active_shape_id)
                        .copied()
                        .unwrap_or(self.fallback_arrow)
                } else {
                    self.fallback_arrow
                };
                SetCursor(if cursor.is_invalid() {
                    self.fallback_arrow
                } else {
                    cursor
                });
            }
        }

        pub fn cached_count(&self) -> usize {
            self.handles.len()
        }
    }

    impl Drop for NativeCursorManager {
        fn drop(&mut self) {
            for (_, hcursor) in self.handles.drain() {
                unsafe {
                    let _ = DestroyIcon(HICON(hcursor.0));
                }
            }
        }
    }

    fn create_hcursor_from_bgra(shape: &CursorShape) -> Option<HCURSOR> {
        let w = i32::from(shape.width);
        let h = i32::from(shape.height);
        if w <= 0 || h <= 0 || shape.bgra.len() < (w as usize) * (h as usize) * 4 {
            return None;
        }
        // Reject completely transparent / blank cursor bitmaps so the mouse cursor NEVER vanishes!
        let visible_pixels = shape.bgra[..(w as usize) * (h as usize) * 4]
            .iter()
            .skip(3)
            .step_by(4)
            .filter(|&&a| a >= 32)
            .count();
        if visible_pixels < 2 {
            return None;
        }

        unsafe {
            let hdc = GetDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    // Negative height -> top-down DIB matching DXGI scanline order.
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let hbm_color = match CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) => bmp,
                Err(_) => {
                    ReleaseDC(None, hdc);
                    return None;
                }
            };
            ReleaseDC(None, hdc);

            if bits.is_null() {
                let _ = DeleteObject(hbm_color);
                return None;
            }

            let byte_len = (w as usize) * (h as usize) * 4;
            std::ptr::copy_nonoverlapping(shape.bgra.as_ptr(), bits.cast::<u8>(), byte_len);

            // Explicit zeroed 1-bpp monochrome mask (alpha channel in 32-bit DIB governs transparency).
            let mask_row_bytes = ((w as usize).div_ceil(16) * 2).max(2);
            let zero_mask = vec![0u8; mask_row_bytes * (h as usize)];
            let hbm_mask = CreateBitmap(w, h, 1, 1, Some(zero_mask.as_ptr().cast()));
            let icon_info = ICONINFO {
                fIcon: BOOL(0), // FALSE -> HCURSOR
                xHotspot: u32::from(shape.hotspot_x),
                yHotspot: u32::from(shape.hotspot_y),
                hbmMask: hbm_mask,
                hbmColor: hbm_color,
            };

            let created = CreateIconIndirect(&icon_info).ok().map(|hicon| HCURSOR(hicon.0));
            let _ = DeleteObject(hbm_color);
            let _ = DeleteObject(hbm_mask);
            created
        }
    }
}

#[cfg(windows)]
pub use win_impl::NativeCursorManager;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use sw_proto::cursor::{normalize_dxgi_cursor, CursorShape, RawCursorFormat};

    #[test]
    fn native_win32_hcursor_creates_caches_and_destroys_cleanly() {
        let mut mgr = NativeCursorManager::new();
        let raw = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
        let shape =
            normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw).unwrap();
        assert!(mgr.register_shape(&shape), "CreateIconIndirect must create real HCURSOR");
        assert_eq!(mgr.cached_count(), 1);
        // Re-registering identical shape hits cache
        assert!(mgr.register_shape(&shape));
        assert_eq!(mgr.cached_count(), 1);
        mgr.set_state(shape.shape_id, true);

        // Fully transparent (alpha=0) cursor shapes must be rejected so the pointer never disappears!
        let blank = CursorShape {
            shape_id: 9999,
            width: 16,
            height: 16,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![0u8; 16 * 16 * 4],
        };
        assert!(!mgr.register_shape(&blank), "blank transparent cursor must be rejected");
        assert_eq!(mgr.cached_count(), 1);
    }
}
