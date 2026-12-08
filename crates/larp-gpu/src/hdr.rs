//! HDR10 presentation (`LARP_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode` and configures
//! the swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
//!
//! Ported from Darner (`host/hdr.rs`, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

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
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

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
fn output_desc(monitor: HMONITOR) -> Option<DXGI_OUTPUT_DESC1> {
    if monitor.0.is_null() {
        return None;
    }
    // SAFETY: plain DXGI enumeration and descriptor queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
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
    let Some(d) = output_desc(monitor) else {
        tracing::warn!(
            monitor = monitor.0 as usize,
            "HDR: could not query the window's DXGI output; falling back to SDR"
        );
        return None;
    };
    let name_end = d.DeviceName.iter().position(|&ch| ch == 0).unwrap_or(d.DeviceName.len());
    tracing::info!(
        display = %String::from_utf16_lossy(&d.DeviceName[..name_end]),
        monitor = d.Monitor.0 as usize,
        provisional = hwnd.is_none(),
        color_space = d.ColorSpace.0,
        min_nits = d.MinLuminance,
        max_nits = d.MaxLuminance,
        max_full_nits = d.MaxFullFrameLuminance,
        "HDR display output queried via DXGI"
    );
    if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
        tracing::warn!(
            color_space = d.ColorSpace.0,
            "HDR: Windows display is not in HDR mode; falling back to SDR"
        );
        return None;
    }
    let override_max = std::env::var("LARP_HDR_MAX_NITS")
        .or_else(|_| std::env::var("DARNER_HDR_MAX_NITS"))
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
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

/// Configures the swap chain color space for HDR10 when `LARP_HDR=1` is active
/// and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT, hwnd: HWND) {
    // Use the actual swap-chain window, including its first creation before
    // the host has published that window to the title's display query.
    let want_hdr = format == DXGI_FORMAT_R10G10B10A2_UNORM
        && hdr_enabled()
        && display_info_for_window(Some(hwnd)).is_some();
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            tracing::info!("swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active");
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    }
}
