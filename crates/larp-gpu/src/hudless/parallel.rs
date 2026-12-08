//! HUD-free captures private to Parallel Streamline. The command-list
//! recording and SDK consumer both hold a lease on the texture.

use super::{CARD_COPY, INTERFACE_COMPOSITE, HostList, HostPipeline, This, lock};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

pub(crate) const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
const HUD_RING: usize = 4;
const CACHE_IDLE_MS: u64 = 30_000;

static SHOWN: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

pub(crate) struct Capture {
    target: usize,
    pub(crate) texture: Arc<ID3D12Resource>,
}

pub(crate) struct Frame {
    pub(crate) capture: Arc<Capture>,
    pub(crate) compute_fence: u64,
}

static PENDING: Mutex<Vec<(u64, Weak<Capture>)>> = Mutex::new(Vec::new());
static SUBMITTED: Mutex<Vec<Frame>> = Mutex::new(Vec::new());
static POOL: Mutex<Vec<(Arc<ID3D12Resource>, u64)>> = Mutex::new(Vec::new());

pub(crate) fn wanted() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    !*OFF.get_or_init(|| std::env::var("LARP_FG_HUDLESS")
        .is_ok_and(|v| matches!(v.trim(), "0" | "off" | "false" | "no")))
        && crate::slfg::live() && crate::dlssfg::asked_count() != 0
}

fn reserve(target: &ID3D12Resource) -> Option<Arc<ID3D12Resource>> {
    let mut desc = unsafe { target.GetDesc() };
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.DepthOrArraySize != 1
        || desc.MipLevels != 1 || desc.SampleDesc.Count != 1 {
        return None;
    }
    desc.Format = crate::host::swap_format(desc.Format)?;
    desc.Flags = D3D12_RESOURCE_FLAG_NONE;
    desc.Alignment = 0;
    let matches = |texture: &ID3D12Resource| {
        let old = unsafe { texture.GetDesc() };
        old.Width == desc.Width && old.Height == desc.Height && old.Format == desc.Format
    };
    let now = crate::host::now_ms();
    let mut pool = lock(&POOL);
    pool.retain(|(texture, _)| Arc::strong_count(texture) > 1 || matches(texture));
    if let Some((texture, used)) = pool.iter_mut().find(|(texture, _)| {
        Arc::strong_count(texture) == 1 && matches(texture)
    }) {
        *used = now;
        return Some(texture.clone());
    }
    if pool.len() >= HUD_RING { return None; }
    let texture = Arc::new(crate::dlssfg::texture(&desc, REST)?);
    pool.push((texture.clone(), now));
    Some(texture)
}

pub(crate) fn before_target_draw(list: &HostList, target: This, pipeline: &HostPipeline, triangle: bool) {
    if !triangle || !INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash)) {
        return;
    }
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) { return; }
    if lock(&PENDING).iter().any(|(id, capture)| *id == list.id() && capture.strong_count() != 0) {
        return;
    }
    let Some(host_texture) = crate::resource::host_copy(target) else { return };
    let Some(layout) = list.layout_now(&host_texture) else { return };
    let Some(copy) = reserve(texture) else { return };
    crate::cardzones::own(list, CARD_COPY);
    let [to, back] = crate::barriers::around(texture, crate::barriers::WHOLE, layout, crate::barriers::ACCESS_COPY_SOURCE);
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&to));
    unsafe {
        list.list.ResourceBarrier(&[crate::host::transition(&copy, REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
        list.list.CopyResource(copy.as_ref(), texture);
        list.list.ResourceBarrier(&[crate::host::transition(&copy, D3D12_RESOURCE_STATE_COPY_DEST, REST)]);
    }
    crate::barriers::record_textures(&list.list, std::slice::from_ref(&back));
    list.keep(copy.as_ref());
    list.hold(Box::new(host_texture));
    let capture = Arc::new(Capture { target: shown, texture: copy });
    let mut pending = lock(&PENDING);
    pending.retain(|(id, weak)| *id != list.id() && weak.strong_count() != 0);
    pending.push((list.id(), Arc::downgrade(&capture)));
    drop(pending);
    list.hold(Box::new(capture));
}

// This is called after the actual host list, not the title queue's
// submission request. Abandoned list recordings own only weak entries here.
pub(crate) fn discard(list: &HostList) {
    lock(&PENDING).retain(|(id, _)| *id != list.id());
}

pub(crate) fn submitted(list: &HostList, compute_fence: u64) {
    let capture = {
        let mut pending = lock(&PENDING);
        let Some(at) = pending.iter().position(|(id, _)| *id == list.id()) else { return };
        pending.swap_remove(at).1.upgrade()
    };
    if let Some(capture) = capture {
        let mut submitted = lock(&SUBMITTED);
        if submitted.len() >= 8 { submitted.remove(0); }
        submitted.push(Frame { capture, compute_fence });
    }
}

pub(crate) fn presented(shown: &ID3D12Resource) -> Option<Frame> {
    let addr = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == addr) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Relaxed) as usize % SHOWN.len()].store(addr, Relaxed);
    }
    let mut submitted = lock(&SUBMITTED);
    let first = submitted.iter().position(|c| c.capture.target == addr)
        .map(|i| submitted.remove(i));
    submitted.retain(|c| c.capture.target != addr);
    first
}

pub(crate) fn clear() {
    lock(&PENDING).clear();
    lock(&SUBMITTED).clear();
}

pub(crate) fn release_cache() {
    lock(&POOL).clear();
}

pub(crate) fn sweep_idle(now: u64) {
    if let Ok(mut pool) = POOL.try_lock() {
        pool.retain(|(texture, last)| Arc::strong_count(texture) > 1
            || now.saturating_sub(*last) < CACHE_IDLE_MS);
    }
}
