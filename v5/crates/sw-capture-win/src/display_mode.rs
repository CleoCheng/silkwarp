//! Safe session-scoped remote display resolution selection, Win32 `CDS_TEST` preflight,
//! temporary mode switching (`CDS_TYPE(0)` — never writes registry), and mandatory restoration.

use std::cmp::Reverse;
use std::collections::HashMap;

/// Enumerated display mode candidate (pure data, cross-platform unit-testable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayModeCandidate {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub bits_per_pel: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeMatchTier {
    /// Exact match for target `(width, height)`.
    Exact,
    /// Same orientation and aspect ratio error <= 10%.
    NearestSameAspect,
    /// Same orientation and aspect ratio error <= 22% (e.g. 16:10 display receiving 16:9 preset).
    NearestRelaxedAspect,
}

impl ModeMatchTier {
    fn rank(self) -> u8 {
        match self {
            Self::Exact => 0,
            Self::NearestSameAspect => 1,
            Self::NearestRelaxedAspect => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedDisplayMode {
    pub mode: DisplayModeCandidate,
    pub tier: ModeMatchTier,
}

/// Outcome returned by `DxgiCapture::set_display_resolution` so `sw-host` can either
/// rebuild native capture/encode or fall back cleanly to zero-copy GPU scaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionSwitchOutcome {
    /// Active display is already at the requested resolution.
    AlreadyAtTarget { width: u32, height: u32 },
    /// Win32 session-temporary display mode applied (original `DEVMODEW` saved for mandatory restore).
    AppliedOsMode {
        width: u32,
        height: u32,
        refresh_hz: u32,
        tier: ModeMatchTier,
    },
    /// Active desktop is a Windows secure desktop (`Winlogon`/lock screen/UAC); OS mode change skipped safely.
    RejectedSecureDesktop,
    /// Driver reported no compatible mode, `CDS_TEST` rejected all candidates, or `ChangeDisplaySettingsExW` failed.
    UnsupportedOrFailed { disp_change_code: i32 },
}

/// Ranks up to 5 deduplicated `(width, height)` display modes by exact match, aspect-ratio proximity,
/// pixel distance, and refresh-rate proximity while strictly preserving orientation and 32-bpp safety.
pub fn rank_display_mode_candidates(
    candidates: &[DisplayModeCandidate],
    current: DisplayModeCandidate,
    target_w: u32,
    target_h: u32,
) -> Vec<SelectedDisplayMode> {
    if target_w < 640 || target_h < 480 || current.width == 0 || current.height == 0 {
        return Vec::new();
    }
    let current_landscape = current.width >= current.height;
    let cur_hz = current.refresh_hz.max(60);

    // 1. Base filter + deduplicate by (width, height), keeping the refresh rate closest to current
    //    (tie-breaking in favor of higher refresh rate).
    let mut best_by_dims: HashMap<(u32, u32), DisplayModeCandidate> = HashMap::new();
    for &c in candidates {
        if c.bits_per_pel != 32 || c.width < 640 || c.height < 480 {
            continue;
        }
        if (c.width >= c.height) != current_landscape {
            continue;
        }
        let key = (c.width, c.height);
        match best_by_dims.get(&key) {
            None => {
                best_by_dims.insert(key, c);
            }
            Some(&prev) => {
                let c_diff = c.refresh_hz.abs_diff(cur_hz);
                let p_diff = prev.refresh_hz.abs_diff(cur_hz);
                if (c_diff, Reverse(c.refresh_hz)) < (p_diff, Reverse(prev.refresh_hz)) {
                    best_by_dims.insert(key, c);
                }
            }
        }
    }

    let target_ar = f64::from(target_w) / f64::from(target_h);
    let mut scored: Vec<(u8, u64, u32, Reverse<u32>, SelectedDisplayMode)> = Vec::new();

    for c in best_by_dims.into_values() {
        let tier = if c.width == target_w && c.height == target_h {
            ModeMatchTier::Exact
        } else {
            let cand_ar = f64::from(c.width) / f64::from(c.height);
            let ar_err = ((cand_ar - target_ar) / target_ar).abs();
            if ar_err <= 0.10 {
                ModeMatchTier::NearestSameAspect
            } else if ar_err <= 0.22 {
                ModeMatchTier::NearestRelaxedAspect
            } else {
                continue;
            }
        };

        let hz_diff = c.refresh_hz.abs_diff(cur_hz);
        let score = u64::from(c.width.abs_diff(target_w)) * 2
            + u64::from(c.height.abs_diff(target_h)) * 2
            + u64::from(hz_diff / 10);

        scored.push((
            tier.rank(),
            score,
            hz_diff,
            Reverse(c.refresh_hz),
            SelectedDisplayMode { mode: c, tier },
        ));
    }

    scored.sort_by_key(|&(rank, score, hz_diff, rev_hz, sel)| {
        (
            rank,
            score,
            hz_diff,
            rev_hz,
            Reverse(sel.mode.width),
            Reverse(sel.mode.height),
        )
    });
    scored.truncate(5);
    scored.into_iter().map(|(_, _, _, _, sel)| sel).collect()
}

/// Selects the single best supported display mode for `(target_w, target_h)`.
pub fn select_best_display_mode(
    candidates: &[DisplayModeCandidate],
    current: DisplayModeCandidate,
    target_w: u32,
    target_h: u32,
) -> Option<SelectedDisplayMode> {
    rank_display_mode_candidates(candidates, current, target_w, target_h)
        .into_iter()
        .next()
}

#[cfg(windows)]
pub(crate) mod win_mode {
    use super::{DisplayModeCandidate, ModeMatchTier};
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::POINT,
            Graphics::Gdi::{
                ChangeDisplaySettingsExW, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint,
                CDS_TEST, CDS_TYPE, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
                DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
                ENUM_DISPLAY_SETTINGS_MODE, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
            },
        },
    };

    /// Original pre-session display mode snapshot kept in memory until restored.
    pub(crate) struct SavedDisplayMode {
        pub device_name: String,
        pub devmode: DEVMODEW,
    }

    // SAFETY: SavedDisplayMode holds plain POD values (String + DEVMODEW) owned exclusively
    // by DxgiCapture on the single host capture loop.
    unsafe impl Send for SavedDisplayMode {}

    fn utf16_nul(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = s.encode_utf16().collect();
        v.push(0);
        v
    }

    fn utf16z_to_string(slice: &[u16]) -> String {
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16_lossy(&slice[..end])
    }

    /// Resolves the Win32 GDI display device name (e.g. `\\.\DISPLAY1`) containing `(left + 1, top + 1)`.
    pub(crate) fn resolve_device_name_from_point(left: i32, top: i32) -> Option<String> {
        unsafe {
            let hmon = MonitorFromPoint(
                POINT {
                    x: left.saturating_add(1),
                    y: top.saturating_add(1),
                },
                MONITOR_DEFAULTTONEAREST,
            );
            if hmon.is_invalid() {
                return None;
            }
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
                return None;
            }
            let name = utf16z_to_string(&mi.szDevice);
            if name.trim().is_empty() {
                None
            } else {
                Some(name)
            }
        }
    }

    /// Queries the current live `DEVMODEW` for `device_name`.
    pub(crate) fn query_current_devmode(
        device_name: &str,
    ) -> Option<(DEVMODEW, DisplayModeCandidate)> {
        let dev_w = utf16_nul(device_name);
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(PCWSTR(dev_w.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool()
        };
        if !ok || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
            return None;
        }
        let cand = DisplayModeCandidate {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency,
            bits_per_pel: dm.dmBitsPerPel,
        };
        Some((dm, cand))
    }

    /// Enumerates all supported graphics modes for `device_name` (read-only, zero screen mutation).
    pub(crate) fn enumerate_supported_modes(device_name: &str) -> Vec<DisplayModeCandidate> {
        let dev_w = utf16_nul(device_name);
        let mut out = Vec::with_capacity(64);
        for mode_idx in 0..4096u32 {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(dev_w.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(mode_idx),
                    &mut dm,
                )
                .as_bool()
            };
            if !ok {
                break;
            }
            if dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
                out.push(DisplayModeCandidate {
                    width: dm.dmPelsWidth,
                    height: dm.dmPelsHeight,
                    refresh_hz: dm.dmDisplayFrequency,
                    bits_per_pel: dm.dmBitsPerPel,
                });
            }
        }
        out
    }

    /// Builds a candidate `DEVMODEW` from `cur_dm` and `mode`.
    /// Omits `DM_DISPLAYFREQUENCY` when `mode.refresh_hz <= 1` (Windows default-rate sentinel
    /// frequently returned by IddCx virtual display drivers) to avoid spurious `DISP_CHANGE_BADMODE`.
    pub(crate) fn build_candidate_devmode(
        cur_dm: &DEVMODEW,
        mode: DisplayModeCandidate,
    ) -> DEVMODEW {
        let mut next_dm = *cur_dm;
        next_dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        next_dm.dmPelsWidth = mode.width;
        next_dm.dmPelsHeight = mode.height;
        next_dm.dmBitsPerPel = 32;
        let mut fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
        if mode.refresh_hz > 1 {
            next_dm.dmDisplayFrequency = mode.refresh_hz;
            fields |= DM_DISPLAYFREQUENCY;
        }
        next_dm.dmFields = fields;
        next_dm
    }

    /// Phase 1 preflight: clones `cur_dm`, updates resolution/bpp/refresh fields, and runs `CDS_TEST`.
    pub(crate) fn preflight_display_mode(
        device_name: &str,
        cur_dm: &DEVMODEW,
        mode: DisplayModeCandidate,
    ) -> Result<DEVMODEW, i32> {
        let dev_w = utf16_nul(device_name);
        let next_dm = build_candidate_devmode(cur_dm, mode);

        let res = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(dev_w.as_ptr()),
                Some(&next_dm),
                None,
                CDS_TEST,
                None,
            )
        };
        if res == DISP_CHANGE_SUCCESSFUL {
            Ok(next_dm)
        } else {
            Err(res.0)
        }
    }

    /// Phase 2 apply: strictly uses `CDS_TYPE(0)` (session-temporary, NEVER writes registry!).
    pub(crate) fn apply_temporary_display_mode(
        device_name: &str,
        next_dm: &DEVMODEW,
        tier: ModeMatchTier,
    ) -> Result<(), i32> {
        let dev_w = utf16_nul(device_name);
        let res = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(dev_w.as_ptr()),
                Some(next_dm),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if res == DISP_CHANGE_SUCCESSFUL {
            tracing::info!(
                device = device_name,
                width = next_dm.dmPelsWidth,
                height = next_dm.dmPelsHeight,
                refresh_hz = next_dm.dmDisplayFrequency,
                ?tier,
                "Applied session-temporary display resolution (registry untouched)"
            );
            Ok(())
        } else {
            Err(res.0)
        }
    }

    /// Restores a previously saved `DEVMODEW` strictly in temporary mode, with Windows native
    /// `lpdevmode = NULL, dwflags = 0` registry-default fallback if the explicit restore fails.
    pub(crate) fn restore_saved_display_mode(saved: &SavedDisplayMode) -> bool {
        let dev_w = utf16_nul(&saved.device_name);
        let res = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(dev_w.as_ptr()),
                Some(&saved.devmode),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if res == DISP_CHANGE_SUCCESSFUL {
            tracing::info!(
                device = %saved.device_name,
                width = saved.devmode.dmPelsWidth,
                height = saved.devmode.dmPelsHeight,
                refresh_hz = saved.devmode.dmDisplayFrequency,
                "Restored original pre-session display resolution cleanly"
            );
            return true;
        }
        tracing::warn!(
            device = %saved.device_name,
            code = res.0,
            "Explicit DEVMODEW restore failed; falling back to Windows registry-default restore (lpdevmode=NULL, flags=0)"
        );
        let fallback = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(dev_w.as_ptr()), None, None, CDS_TYPE(0), None)
        };
        fallback == DISP_CHANGE_SUCCESSFUL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_display_mode_exact_nearest_relaxed_and_orientation() {
        let current_landscape = DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            bits_per_pel: 32,
        };
        let candidates = vec![
            // Invalid bpp & sub-minimum modes must be rejected
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 144,
                bits_per_pel: 16,
            },
            DisplayModeCandidate {
                width: 320,
                height: 240,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            // Portrait mode must be rejected when current monitor is landscape
            DisplayModeCandidate {
                width: 1080,
                height: 1920,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            // Multiple refresh rates for 1920x1080
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 165,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1600,
                height: 900,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 2560,
                height: 1600,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
        ];

        // 1. Exact match chooses refresh rate closest to current (165 is 21Hz away vs 120 is 24Hz away)
        let exact = select_best_display_mode(&candidates, current_landscape, 1920, 1080).unwrap();
        assert_eq!(exact.tier, ModeMatchTier::Exact);
        assert_eq!(exact.mode.width, 1920);
        assert_eq!(exact.mode.height, 1080);
        assert_eq!(exact.mode.refresh_hz, 165);
        assert_eq!(exact.mode.bits_per_pel, 32);

        // Tie-break on refresh distance: current=100Hz, candidates 60Hz (diff 40) vs 140Hz (diff 40) -> higher 140Hz wins
        let tie_cur = DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 100,
            bits_per_pel: 32,
        };
        let tie_cands = vec![
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 140,
                bits_per_pel: 32,
            },
        ];
        let tie_sel = select_best_display_mode(&tie_cands, tie_cur, 1920, 1080).unwrap();
        assert_eq!(tie_sel.mode.refresh_hz, 140);

        // 2. NearestSameAspect (16:9 target 1680x945 -> picks 1600x900)
        let near = select_best_display_mode(&candidates, current_landscape, 1680, 945).unwrap();
        assert_eq!(near.tier, ModeMatchTier::NearestSameAspect);
        assert_eq!((near.mode.width, near.mode.height), (1600, 900));

        // 3. 16:10 laptop display receiving 16:9 preset (1920x1080) with only 16:10 modes available
        let current_16_10 = DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 60,
            bits_per_pel: 32,
        };
        let modes_16_10 = vec![
            DisplayModeCandidate {
                width: 1920,
                height: 1200,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
            DisplayModeCandidate {
                width: 1680,
                height: 1050,
                refresh_hz: 60,
                bits_per_pel: 32,
            },
        ];
        let compat_16_10 = select_best_display_mode(&modes_16_10, current_16_10, 1920, 1080).unwrap();
        assert_eq!((compat_16_10.mode.width, compat_16_10.mode.height), (1920, 1200));
        assert_eq!(compat_16_10.tier, ModeMatchTier::NearestSameAspect);

        // 4. NearestRelaxedAspect: 4:3 mode (1280x960, AR=1.333) vs 16:10 target (1280x800, AR=1.6 -> err 16.6% <= 22%)
        let modes_4_3 = vec![DisplayModeCandidate {
            width: 1280,
            height: 960,
            refresh_hz: 60,
            bits_per_pel: 32,
        }];
        let relaxed = select_best_display_mode(&modes_4_3, current_16_10, 1280, 800).unwrap();
        assert_eq!(relaxed.tier, ModeMatchTier::NearestRelaxedAspect);
        assert_eq!((relaxed.mode.width, relaxed.mode.height), (1280, 960));

        // 5. Portrait orientation lock: portrait monitor MUST NOT flip to landscape modes
        let current_portrait = DisplayModeCandidate {
            width: 1440,
            height: 2560,
            refresh_hz: 60,
            bits_per_pel: 32,
        };
        let portrait_sel = select_best_display_mode(&candidates, current_portrait, 1080, 1920).unwrap();
        assert_eq!(portrait_sel.tier, ModeMatchTier::Exact);
        assert_eq!((portrait_sel.mode.width, portrait_sel.mode.height), (1080, 1920));
        // Landscape-only list for portrait monitor -> None (never flips!)
        let landscape_only = vec![DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        }];
        assert!(select_best_display_mode(&landscape_only, current_portrait, 1920, 1080).is_none());

        // 6. Ranked list deduplicates (width, height) and caps at 5
        let ranked = rank_display_mode_candidates(&candidates, current_landscape, 1920, 1080);
        assert!(ranked.len() <= 5);
        assert_eq!(ranked[0].mode.width, 1920);
        assert_eq!(ranked[0].mode.height, 1080);
    }

    #[cfg(windows)]
    #[test]
    fn preflight_devmode_omits_display_frequency_when_refresh_hz_is_sentinel() {
        use windows::Win32::Graphics::Gdi::{
            DEVMODEW, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
        };

        let cur = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmPelsWidth: 2560,
            dmPelsHeight: 1440,
            dmBitsPerPel: 32,
            dmDisplayFrequency: 60,
            ..Default::default()
        };

        for sentinel_hz in [0u32, 1u32] {
            let dm = win_mode::build_candidate_devmode(
                &cur,
                DisplayModeCandidate {
                    width: 1920,
                    height: 1080,
                    refresh_hz: sentinel_hz,
                    bits_per_pel: 32,
                },
            );
            assert_eq!(dm.dmPelsWidth, 1920);
            assert_eq!(dm.dmPelsHeight, 1080);
            assert_eq!(dm.dmBitsPerPel, 32);
            assert_eq!(
                dm.dmFields & (DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL),
                DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL
            );
            assert_eq!(
                (dm.dmFields & DM_DISPLAYFREQUENCY).0,
                0,
                "DM_DISPLAYFREQUENCY must NOT be set when refresh_hz={sentinel_hz}"
            );
        }

        let explicit = win_mode::build_candidate_devmode(
            &cur,
            DisplayModeCandidate {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                bits_per_pel: 32,
            },
        );
        assert_eq!(explicit.dmDisplayFrequency, 120);
        assert_eq!(
            explicit.dmFields & DM_DISPLAYFREQUENCY,
            DM_DISPLAYFREQUENCY,
            "DM_DISPLAYFREQUENCY must be set when refresh_hz > 1"
        );
    }
}
