//! HDR10 presentation (`LARP_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and configures
//! the swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! Ported from Darner (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_MOVE, WM_SETTINGCHANGE,
    WM_SIZE, WM_WINDOWPOSCHANGED,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

const WINDOW_MOVED: u8 = 1;
const DISPLAY_CHANGED: u8 = 2;
static CHANGES: AtomicU8 = AtomicU8::new(0);

fn message_change(message: u32) -> u8 {
    match message {
        WM_WINDOWPOSCHANGED | WM_MOVE | WM_SIZE | WM_DPICHANGED | WM_EXITSIZEMOVE => WINDOW_MOVED,
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE => DISPLAY_CHANGED,
        _ => 0,
    }
}

/// Both the title and the fallback window forward these messages. Do not
/// query DXGI or touch the swap chain on the window's message thread.
pub(crate) fn window_message(message: u32) {
    let change = message_change(message);
    if change != 0 && hdr_enabled() {
        CHANGES.fetch_or(change, Ordering::Release);
    }
}

fn take_changes() -> u8 {
    if CHANGES.load(Ordering::Acquire) == 0 {
        0
    } else {
        CHANGES.swap(0, Ordering::AcqRel)
    }
}

/// Whether HDR10 output was opted in via `LARP_HDR=1`.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_HDR").is_ok_and(|v| asked_on(&v))
            || std::env::var("DARNER_HDR").is_ok_and(|v| asked_on(&v))
    })
}

/// Whether a `LARP_HDR` value asks for HDR10: `1`, the spaces around it
/// left out (a cmd line's `set LARP_HDR=1 && ...` leaves `1 `, which kept
/// HDR off with nothing said), as `LARP_HDR_PAPER_WHITE` is read.
fn asked_on(value: &str) -> bool {
    value.trim() == "1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_is_asked_for_by_1_with_spaces_around_it() {
        // `set LARP_HDR=1 && larp.exe ...` in cmd leaves `1 `.
        for v in ["1", "1 ", " 1", "\t1\r\n"] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in ["", "0", " 0 ", "10", "on"] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }

    #[test]
    fn hdr_output_matches_the_requested_monitor_not_the_first_adapter() {
        let internal = HMONITOR(1usize as *mut _);
        let external = HMONITOR(2usize as *mut _);
        let mut outputs = [
            DXGI_OUTPUT_DESC1 {
                Monitor: internal,
                AttachedToDesktop: true.into(),
                MaxLuminance: 291.0,
                MaxFullFrameLuminance: 291.0,
                ..Default::default()
            },
            DXGI_OUTPUT_DESC1 {
                Monitor: external,
                AttachedToDesktop: true.into(),
                MaxLuminance: 1150.0,
                MaxFullFrameLuminance: 400.0,
                ..Default::default()
            },
        ];
        let select = |outputs: &[DXGI_OUTPUT_DESC1], monitor| {
            outputs.iter().find(|desc| matches_monitor(desc, monitor))
                .map(|desc| luminance(desc, None))
        };
        assert_eq!(select(&outputs, external), Some([0.001, 1150.0, 400.0]));
        assert_eq!(select(&outputs, internal), Some([0.001, 291.0, 291.0]));
        // Re-querying after the output changes reads the new descriptor.
        outputs[1].MaxLuminance = 800.0;
        assert_eq!(select(&outputs, external), Some([0.001, 800.0, 400.0]));
        outputs[1].AttachedToDesktop = false.into();
        assert_eq!(select(&outputs, external), None);
    }

    #[test]
    fn hdr_window_notifications_distinguish_movement_and_display_changes() {
        for message in [WM_WINDOWPOSCHANGED, WM_MOVE, WM_SIZE, WM_DPICHANGED, WM_EXITSIZEMOVE] {
            assert_eq!(message_change(message), WINDOW_MOVED);
        }
        for message in [WM_DISPLAYCHANGE, WM_SETTINGCHANGE] {
            assert_eq!(message_change(message), DISPLAY_CHANGED);
        }
        assert_eq!(message_change(0), 0);
    }

    #[test]
    fn hdr_swap_chain_encoding_follows_the_title_plane() {
        assert!(wants_hdr(true, DXGI_FORMAT_R10G10B10A2_UNORM, true));
        assert!(!wants_hdr(true, DXGI_FORMAT_R10G10B10A2_UNORM, false));
        assert!(!wants_hdr(false, DXGI_FORMAT_R10G10B10A2_UNORM, true));
        assert!(!wants_hdr(true, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM, true));
    }

    #[test]
    fn hdr_luminance_preserves_explicit_peak_override() {
        let desc = DXGI_OUTPUT_DESC1 {
            MinLuminance: 0.02,
            MaxLuminance: 1150.0,
            MaxFullFrameLuminance: 400.0,
            ..Default::default()
        };
        assert_eq!(luminance(&desc, Some(300.0)), [0.02, 300.0, 300.0]);
        assert_eq!(luminance(&desc, Some(1200.0)), [0.02, 1200.0, 400.0]);
    }
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// SDR UI paper white brightness in nits on an HDR10 output (`LARP_HDR_PAPER_WHITE`, 80..=500, default 150).
pub fn paper_white() -> f32 {
    static NITS: OnceLock<f32> = OnceLock::new();
    *NITS.get_or_init(|| {
        std::env::var("LARP_HDR_PAPER_WHITE")
            .or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE"))
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(150.0)
            .clamp(80.0, 500.0)
    })
}

/// Before the title has a visible window, Windows' primary monitor is
/// the provisional output. The first actual window replaces that choice.
fn output_monitor(hwnd: Option<HWND>) -> HMONITOR {
    // SAFETY: plain monitor queries; a stale window yields no monitor.
    unsafe {
        match hwnd {
            Some(hwnd) => MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        }
    }
}

fn matches_monitor(desc: &DXGI_OUTPUT_DESC1, monitor: HMONITOR) -> bool {
    desc.AttachedToDesktop.as_bool() && desc.Monitor == monitor
}

/// The GPU running D3D12 need not own the display (hybrid graphics).
/// Enumerate all adapters and select the attached DXGI output with the
/// window's monitor handle. Never substitute another monitor's luminance.
fn output_desc(factory: &IDXGIFactory1, monitor: HMONITOR) -> Option<DXGI_OUTPUT_DESC1> {
    if monitor.0.is_null() {
        return None;
    }
    // SAFETY: plain DXGI enumeration and descriptor queries.
    unsafe {
        for adapter_index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(adapter_index) else {
                break;
            };
            for output_index in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_index) else {
                    break;
                };
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                if let Ok(desc) = output6.GetDesc1()
                    && matches_monitor(&desc, monitor)
                {
                    return Some(desc);
                }
            }
        }
        None
    }
}

/// Host display HDR luminance [min, max, max_full_frame] in nits when
/// LARP_HDR=1 and the Windows display is in HDR mode. The title calls this
/// when negotiating HDR; query the current output each time so a move,
/// output-mode change or an early query before window creation cannot
/// permanently cache another display's parameters.
pub fn display_info() -> Option<[f32; 3]> {
    if !hdr_enabled() {
        return None;
    }
    display_info_for_window(crate::host::hdr_window())
}

fn display_info_for_window(hwnd: Option<HWND>) -> Option<[f32; 3]> {
    let monitor = output_monitor(hwnd);
    // SAFETY: creation of a fresh DXGI factory for this negotiation.
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok();
    display_info_for_monitor(factory.as_ref(), monitor, hwnd.is_none())
}

fn display_info_for_monitor(
    factory: Option<&IDXGIFactory1>,
    monitor: HMONITOR,
    provisional: bool,
) -> Option<[f32; 3]> {
    let Some(d) = factory.and_then(|factory| output_desc(factory, monitor)) else {
        tracing::warn!(
            monitor = monitor.0 as usize,
            "HDR: could not query the window's DXGI output"
        );
        return None;
    };
    let name_end = d.DeviceName.iter().position(|&ch| ch == 0).unwrap_or(d.DeviceName.len());
    tracing::info!(
        display = %String::from_utf16_lossy(&d.DeviceName[..name_end]),
        monitor = d.Monitor.0 as usize,
        provisional,
        color_space = d.ColorSpace.0,
        min_nits = d.MinLuminance,
        max_nits = d.MaxLuminance,
        max_full_nits = d.MaxFullFrameLuminance,
        "HDR display output queried via DXGI"
    );
    if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
        tracing::warn!(
            color_space = d.ColorSpace.0,
            "HDR: Windows display is not in HDR mode"
        );
        return None;
    }
    let override_max = std::env::var("LARP_HDR_MAX_NITS")
        .or_else(|_| std::env::var("DARNER_HDR_MAX_NITS"))
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|n| n.clamp(200.0, 10_000.0));
    Some(luminance(&d, override_max))
}

fn luminance(d: &DXGI_OUTPUT_DESC1, override_max: Option<f32>) -> [f32; 3] {
    let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
        d.MinLuminance
    } else {
        0.001
    };
    let mut max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
        d.MaxLuminance
    } else {
        1000.0
    };
    let mut max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
        d.MaxFullFrameLuminance
    } else {
        max
    };
    if let Some(m) = override_max {
        max = m;
        max_full = max_full.min(m);
    }
    [min, max, max_full]
}

/// Presentation-side state owned by the existing presenter lock. Window
/// moves coalesce into one notification; moving within the same monitor
/// only checks its handle. DXGI has no reliable Win32 notification for all
/// Advanced Color changes, so check factory freshness at most once a second
/// using the host's existing coarse clock.
pub(crate) struct Presentation {
    enabled: bool,
    monitor: HMONITOR,
    factory: Option<IDXGIFactory1>,
    next_check_ms: u64,
    hdr_encoding: bool,
}

impl Presentation {
    pub(crate) fn new() -> Self {
        Self {
            enabled: hdr_enabled(),
            monitor: HMONITOR::default(),
            factory: None,
            next_check_ms: 0,
            hdr_encoding: false,
        }
    }

    /// Returns the required swap-chain encoding when it must be applied.
    /// Display capability guides the title's HDR negotiation, while the
    /// actual plane determines how the submitted pixels must be interpreted.
    /// In particular, preserve PQ when an HDR-producing title is moved to an
    /// SDR monitor until it changes the encoding of its own output.
    pub(crate) fn update(
        &mut self,
        hwnd: HWND,
        format: DXGI_FORMAT,
        scene_hdr: bool,
        now_ms: u64,
        force: bool,
    ) -> Option<bool> {
        if !self.enabled {
            return force.then_some(false);
        }
        let encoding = wants_hdr(self.enabled, format, scene_hdr);
        let encoding_changed = encoding != self.hdr_encoding;
        self.hdr_encoding = encoding;
        let changes = take_changes();
        let due = now_ms >= self.next_check_ms;
        let stale = if due {
            self.next_check_ms = now_ms.saturating_add(1000);
            // SAFETY: plain factory freshness query.
            self.factory.as_ref().is_none_or(|factory| !unsafe { factory.IsCurrent() }.as_bool())
        } else {
            false
        };

        let mut refreshed = false;
        if force || changes != 0 || stale {
            let monitor = output_monitor(Some(hwnd));
            let monitor_changed = monitor != self.monitor;
            if force || monitor_changed || changes & DISPLAY_CHANGED != 0 || stale {
                self.monitor = monitor;
                // A fresh factory sees the current monitor topology and
                // Advanced Color state even when the old one is invalid.
                // SAFETY: plain DXGI factory creation.
                self.factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok();
                self.next_check_ms = now_ms.saturating_add(1000);
                let _ = display_info_for_monitor(self.factory.as_ref(), monitor, false);
                // A failed factory creation is retried on the next coarse
                // check, without resetting FG every second on the same monitor.
                refreshed = monitor_changed || self.factory.is_some();
            }
        }
        (force || refreshed || encoding_changed).then_some(encoding)
    }
}

fn wants_hdr(enabled: bool, format: DXGI_FORMAT, scene_hdr: bool) -> bool {
    enabled && scene_hdr && format == DXGI_FORMAT_R10G10B10A2_UNORM
}

/// Configures the swap chain to interpret the title's actual output encoding.
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, want_hdr: bool) {
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    // SAFETY: the presenter serializes color-space changes with its presents.
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed");
        }
    } else if !ok {
        tracing::warn!("swap chain: SetColorSpace1(SDR) failed");
    }
}
