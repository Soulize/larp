//! HDR presentation (`LARP_HDR=1`): display luminance for
//! `XDisplayTryEnableHdrMode`, and the swap chain color space selected from
//! the scene plane passed to PresentX.
//!
//! Ported from Darner (`host/hdr.rs`,
//! 8758f2b32103ee0ffb894b66861fc922b7794788, GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_CUSTOM, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, IDXGIFactory1, IDXGIOutput, IDXGIOutput6, IDXGISwapChain3,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether HDR output was opted in via `LARP_HDR=1`.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_HDR").is_some_and(|v| v == "1")
            || std::env::var_os("DARNER_HDR").is_some_and(|v| v == "1")
    })
}

/// Whether the swap chain is currently presenting HDR10 (PQ / BT.2020) or scRGB.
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

/// The rendering adapter's output, with an HDR-first search across every
/// adapter when the rendering GPU has no display (hybrid graphics).
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: DXGI calls on interfaces held by the host or this function.
    unsafe {
        let own = crate::host::host()
            .and_then(|host| host.adapter.as_ref())
            .map(|adapter| adapter.EnumOutputs(0));
        if let Some(Ok(output)) = &own
            && let Some(desc) = output_description(output)
        {
            return Some(desc);
        }
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut outputs = Vec::new();
        for adapter_index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(adapter_index) else { break };
            for output_index in 0.. {
                let Ok(output) = adapter.EnumOutputs(output_index) else { break };
                outputs.extend(output_description(&output));
            }
        }
        let selected = outputs
            .iter()
            .find(|desc| desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
            .or_else(|| outputs.first())
            .copied();
        if own.is_some() {
            tracing::info!(
                displays = outputs.len(),
                "HDR: rendering adapter has no display; queried outputs on every adapter"
            );
        }
        selected
    }
}

fn output_description(output: &IDXGIOutput) -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: a live DXGI output.
    unsafe { output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok() }
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `LARP_HDR=1` and the Windows display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let Some(d) = output_desc() else {
            tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
            return None;
        };
        tracing::info!(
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
            .filter(|n| n.is_finite())
            .map(|n| n.clamp(200.0, 10_000.0));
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
        Some([min, max, max_full])
    })
}

/// The color space matching the scene plane and the swap chain's storage.
/// An explicit SDR plane stays SDR. When the title omits its color space,
/// retain Darner's HDR format fallback on an HDR display.
pub(crate) fn target_color_space(format: DXGI_FORMAT, plane_color_space: Option<u32>) -> DXGI_COLOR_SPACE_TYPE {
    if display_info().is_none() {
        return DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
    }
    let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32;
    let scrgb = DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709.0 as u32;
    match plane_color_space {
        Some(0) => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        Some(space) if space == pq => {
            if format == DXGI_FORMAT_R10G10B10A2_UNORM {
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            }
        }
        Some(space) if space == scrgb => {
            if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            }
        }
        _ if format == DXGI_FORMAT_R10G10B10A2_UNORM => DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
        _ if format == DXGI_FORMAT_R16G16B16A16_FLOAT => DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
        _ => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    }
}

/// A new swap chain's color space has not yet been applied. FP16 chains
/// start in scRGB, so the cache must not assume an SDR initial state.
pub(crate) fn new_swap_chain() -> DXGI_COLOR_SPACE_TYPE {
    HDR_ACTIVE.store(false, Ordering::Relaxed);
    DXGI_COLOR_SPACE_CUSTOM
}

/// Reapply the color space after ResizeBuffers, including HDR-to-SDR changes.
pub(crate) fn reset(color_space: &mut DXGI_COLOR_SPACE_TYPE) {
    *color_space = new_swap_chain();
}

/// Apply the scene plane's color space before composition and frame generation.
/// Cache only a successful change, so a failed SetColorSpace1 is retried at
/// the next present without repeating the warning each frame.
pub(crate) fn show_color_space(
    swap_chain: &IDXGISwapChain3,
    color_space: &mut DXGI_COLOR_SPACE_TYPE,
    format: DXGI_FORMAT,
    plane_color_space: Option<u32>,
    frame: u64,
) {
    let wanted = target_color_space(format, plane_color_space);
    if *color_space == wanted {
        return;
    }
    // SAFETY: the presenter's live swap chain.
    let support = unsafe { swap_chain.CheckColorSpaceSupport(wanted) }.unwrap_or(0);
    // SAFETY: the presenter's live swap chain and a valid DXGI color space.
    // DXGI reports whether this format/output combination supports it.
    match unsafe { swap_chain.SetColorSpace1(wanted) } {
        Ok(()) => {
            *color_space = wanted;
            HDR_ACTIVE.store(
                wanted == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    || wanted == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                Ordering::Relaxed,
            );
            tracing::info!(
                color_space = wanted.0,
                format = format.0,
                ?plane_color_space,
                support,
                frame,
                "swap chain color space set"
            );
        }
        Err(error) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    %error,
                    color_space = wanted.0,
                    format = format.0,
                    ?plane_color_space,
                    support,
                    frame,
                    "swap chain color space not set; retrying each present (said once)"
                );
            }
        }
    }
}
