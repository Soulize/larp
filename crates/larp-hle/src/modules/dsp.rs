//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Mono 1024-sample convolution runs asynchronously on a small DSP
//! worker pool so the title's audio mixer thread is not blocked on FFT
//! convolution.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution with a 2048-point radix-2 FFT.
//! Unsupported stream kinds, channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;
const FFT_SIZE: usize = 2048;
const HALF_BINS: usize = 1024;
const FFT_LOG2: u32 = 11;
const IR_SENTINEL: u32 = 0xFFFF_ACE1;
const IFFT_SCALE: f32 = 2.0 / (FFT_SIZE as f32);

struct FftPlan {
    bit_rev: [u16; FFT_SIZE],
    fwd_re: Vec<f32>,
    fwd_im: Vec<f32>,
    inv_re: Vec<f32>,
    inv_im: Vec<f32>,
}

static FFT_PLAN: OnceLock<FftPlan> = OnceLock::new();

fn fft_plan() -> &'static FftPlan {
    FFT_PLAN.get_or_init(|| {
        let mut bit_rev = [0u16; FFT_SIZE];
        let shift = u16::BITS - FFT_LOG2;
        for i in 0..FFT_SIZE {
            bit_rev[i] = (i as u16).reverse_bits() >> shift;
        }
        let mut fwd_re = Vec::with_capacity(FFT_SIZE - 1);
        let mut fwd_im = Vec::with_capacity(FFT_SIZE - 1);
        let mut inv_re = Vec::with_capacity(FFT_SIZE - 1);
        let mut inv_im = Vec::with_capacity(FFT_SIZE - 1);
        for stage in 0..FFT_LOG2 {
            let half = 1usize << stage;
            let len = (half << 1) as f64;
            for k in 0..half {
                let angle = 2.0 * std::f64::consts::PI * (k as f64) / len;
                let (sin, cos) = angle.sin_cos();
                let (c, s) = (cos as f32, sin as f32);
                fwd_re.push(c);
                fwd_im.push(-s);
                inv_re.push(c);
                inv_im.push(s);
            }
        }
        FftPlan {
            bit_rev,
            fwd_re,
            fwd_im,
            inv_re,
            inv_im,
        }
    })
}

#[inline(always)]
fn fft_butterfly_block(
    are: &mut [f32],
    aim: &mut [f32],
    bre: &mut [f32],
    bim: &mut [f32],
    wr: &[f32],
    wi: &[f32],
) {
    let len = are
        .len()
        .min(aim.len())
        .min(bre.len())
        .min(bim.len())
        .min(wr.len())
        .min(wi.len());
    let are = &mut are[..len];
    let aim = &mut aim[..len];
    let bre = &mut bre[..len];
    let bim = &mut bim[..len];
    let wr = &wr[..len];
    let wi = &wi[..len];
    for k in 0..len {
        let (ar, ai) = (are[k], aim[k]);
        let (br, bi) = (bre[k], bim[k]);
        let (cr, ci) = (wr[k], wi[k]);
        let tr = br * cr - bi * ci;
        let ti = br * ci + bi * cr;
        are[k] = ar + tr;
        aim[k] = ai + ti;
        bre[k] = ar - tr;
        bim[k] = ai - ti;
    }
}

/// In-place radix-2 DIT FFT over split real/imaginary arrays (unnormalized for
/// both forward and inverse) so butterfly stages auto-vectorize cleanly.
fn fft(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE], inverse: bool) {
    let plan = fft_plan();
    for i in 0..FFT_SIZE {
        let j = plan.bit_rev[i] as usize;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let (tw_re, tw_im) = if inverse {
        (plan.inv_re.as_slice(), plan.inv_im.as_slice())
    } else {
        (plan.fwd_re.as_slice(), plan.fwd_im.as_slice())
    };
    // Stage 0 (half = 1): twiddle is (1.0, 0.0).
    for (rc, ic) in re.chunks_exact_mut(2).zip(im.chunks_exact_mut(2)) {
        let (ar, br) = (rc[0], rc[1]);
        let (ai, bi) = (ic[0], ic[1]);
        rc[0] = ar + br;
        rc[1] = ar - br;
        ic[0] = ai + bi;
        ic[1] = ai - bi;
    }
    // Stage 1 (half = 2): two butterflies per 4-element block.
    let (c0r, c0i, c1r, c1i) = (tw_re[1], tw_im[1], tw_re[2], tw_im[2]);
    for (rc, ic) in re.chunks_exact_mut(4).zip(im.chunks_exact_mut(4)) {
        let (t0r, t0i) = (rc[2] * c0r - ic[2] * c0i, rc[2] * c0i + ic[2] * c0r);
        let (t1r, t1i) = (rc[3] * c1r - ic[3] * c1i, rc[3] * c1i + ic[3] * c1r);
        let (a0r, a0i, a1r, a1i) = (rc[0], ic[0], rc[1], ic[1]);
        rc[0] = a0r + t0r;
        ic[0] = a0i + t0i;
        rc[2] = a0r - t0r;
        ic[2] = a0i - t0i;
        rc[1] = a1r + t1r;
        ic[1] = a1i + t1i;
        rc[3] = a1r - t1r;
        ic[3] = a1i - t1i;
    }
    for stage in 2..FFT_LOG2 {
        let half = 1usize << stage;
        let step = half << 1;
        let wr = &tw_re[(half - 1)..(half - 1 + half)];
        let wi = &tw_im[(half - 1)..(half - 1 + half)];
        for (rc, ic) in re.chunks_exact_mut(step).zip(im.chunks_exact_mut(step)) {
            let (are, bre) = rc.split_at_mut(half);
            let (aim, bim) = ic.split_at_mut(half);
            fft_butterfly_block(are, aim, bre, bim, wr, wi);
        }
    }
}

fn mac_partition_scalar(
    x_re: &[f32],
    x_im: &[f32],
    ir_re: &[f32],
    ir_im: &[f32],
    acc_re: &mut [f32; HALF_BINS],
    acc_im: &mut [f32; HALF_BINS],
) {
    for b in 0..HALF_BINS {
        let (xr, xi) = (x_re[b], x_im[b]);
        let (ir, ii) = (ir_re[b], ir_im[b]);
        acc_re[b] += xr * ir - xi * ii;
        acc_im[b] += xr * ii + xi * ir;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn mac_partition_avx2(
    x_re: &[f32],
    x_im: &[f32],
    ir_re: &[f32],
    ir_im: &[f32],
    acc_re: &mut [f32; HALF_BINS],
    acc_im: &mut [f32; HALF_BINS],
) {
    use std::arch::x86_64::{
        _mm256_fmadd_ps, _mm256_fnmadd_ps, _mm256_loadu_ps, _mm256_storeu_ps,
    };
    debug_assert!(x_re.len() >= HALF_BINS && x_im.len() >= HALF_BINS);
    debug_assert!(ir_re.len() >= HALF_BINS && ir_im.len() >= HALF_BINS);
    let mut b = 0usize;
    while b < HALF_BINS {
        // SAFETY: `b + 8 <= HALF_BINS` (1024 is divisible by 8) and all slices
        // have length >= HALF_BINS.
        unsafe {
            let xr = _mm256_loadu_ps(x_re.as_ptr().add(b));
            let xi = _mm256_loadu_ps(x_im.as_ptr().add(b));
            let ir = _mm256_loadu_ps(ir_re.as_ptr().add(b));
            let ii = _mm256_loadu_ps(ir_im.as_ptr().add(b));
            let ar = _mm256_loadu_ps(acc_re.as_ptr().add(b));
            let ai = _mm256_loadu_ps(acc_im.as_ptr().add(b));
            let ar = _mm256_fnmadd_ps(xi, ii, _mm256_fmadd_ps(xr, ir, ar));
            let ai = _mm256_fmadd_ps(xi, ir, _mm256_fmadd_ps(xr, ii, ai));
            _mm256_storeu_ps(acc_re.as_mut_ptr().add(b), ar);
            _mm256_storeu_ps(acc_im.as_mut_ptr().add(b), ai);
        }
        b += 8;
    }
}

#[inline]
fn mac_partition(
    x_re: &[f32],
    x_im: &[f32],
    ir_re: &[f32],
    ir_im: &[f32],
    acc_re: &mut [f32; HALF_BINS],
    acc_im: &mut [f32; HALF_BINS],
) {
    #[cfg(target_arch = "x86_64")]
    {
        static HAS_AVX2_FMA: OnceLock<bool> = OnceLock::new();
        let avx2_fma = *HAS_AVX2_FMA.get_or_init(|| {
            std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
        });
        if avx2_fma {
            // SAFETY: AVX2 + FMA detected above; all slices have >= HALF_BINS elements.
            unsafe {
                mac_partition_avx2(x_re, x_im, ir_re, ir_im, acc_re, acc_im);
            }
            return;
        }
    }
    mac_partition_scalar(x_re, x_im, ir_re, ir_im, acc_re, acc_im);
}

struct ConvolutionState {
    ir_re: Vec<f32>,
    ir_im: Vec<f32>,
    num_partitions: usize,
    ring_re: Vec<f32>,
    ring_im: Vec<f32>,
    ring_head: usize,
    fft_re: Box<[f32; FFT_SIZE]>,
    fft_im: Box<[f32; FFT_SIZE]>,
}

impl ConvolutionState {
    /// Parses a partitioned frequency-domain IR for mono 1024-sample convolution.
    fn from_desc(desc: &StreamDesc) -> Option<Self> {
        let (kind, frames, channels, ir_floats, ir) =
            (desc.kind, desc.frames, desc.channels, desc.ir_floats, desc.ir);
        if kind != CONVOLUTION || channels != 1 || frames != BLOCK_SIZE as u32 || ir.is_null() {
            return None;
        }
        let mut num_partitions = (ir_floats as usize) / FFT_SIZE;
        if num_partitions == 0 {
            return None;
        }
        // SAFETY: `ir` is non-null and the title provides at least `ir_floats` f32 values.
        let ir_slice = unsafe { std::slice::from_raw_parts(ir, num_partitions * FFT_SIZE) };
        if ir_slice[(num_partitions - 1) * FFT_SIZE].to_bits() == IR_SENTINEL {
            num_partitions -= 1;
        }
        if num_partitions == 0 {
            return None;
        }
        let mut ir_re = Vec::with_capacity(num_partitions * HALF_BINS);
        let mut ir_im = Vec::with_capacity(num_partitions * HALF_BINS);
        for p in 0..num_partitions {
            let part = &ir_slice[p * FFT_SIZE..(p + 1) * FFT_SIZE];
            for b in 0..HALF_BINS {
                ir_re.push(part[2 * b]);
                ir_im.push(part[2 * b + 1]);
            }
        }
        Some(Self {
            ir_re,
            ir_im,
            num_partitions,
            ring_re: vec![0.0; num_partitions * HALF_BINS],
            ring_im: vec![0.0; num_partitions * HALF_BINS],
            ring_head: 0,
            fft_re: Box::new([0.0; FFT_SIZE]),
            fft_im: Box::new([0.0; FFT_SIZE]),
        })
    }

    fn process(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2]) {
        self.fft_re[..BLOCK_SIZE].copy_from_slice(&input[..BLOCK_SIZE]);
        self.fft_re[BLOCK_SIZE..].fill(0.0);
        self.fft_im.fill(0.0);

        fft(&mut self.fft_re, &mut self.fft_im, false);

        let head = self.ring_head;
        let head_offset = head * HALF_BINS;
        self.ring_re[head_offset..head_offset + HALF_BINS].copy_from_slice(&self.fft_re[..HALF_BINS]);
        self.ring_im[head_offset..head_offset + HALF_BINS].copy_from_slice(&self.fft_im[..HALF_BINS]);

        let split = head_offset + HALF_BINS;
        let (ring_re_first, ring_re_second) = self.ring_re.split_at(split);
        let (ring_im_first, ring_im_second) = self.ring_im.split_at(split);
        let (ir_re_first, ir_re_second) = self.ir_re.split_at(split);
        let (ir_im_first, ir_im_second) = self.ir_im.split_at(split);

        let acc_re: &mut [f32; HALF_BINS] = (&mut self.fft_re[..HALF_BINS]).try_into().unwrap();
        let acc_im: &mut [f32; HALF_BINS] = (&mut self.fft_im[..HALF_BINS]).try_into().unwrap();
        acc_re.fill(0.0);
        acc_im.fill(0.0);
        for (rr, ri, ir, ii) in [
            (ring_re_first, ring_im_first, ir_re_first, ir_im_first),
            (ring_re_second, ring_im_second, ir_re_second, ir_im_second),
        ] {
            for (((xr, xi), ir_p), ii_p) in rr
                .chunks_exact(HALF_BINS)
                .rev()
                .zip(ri.chunks_exact(HALF_BINS).rev())
                .zip(ir.chunks_exact(HALF_BINS))
                .zip(ii.chunks_exact(HALF_BINS))
            {
                mac_partition(xr, xi, ir_p, ii_p, acc_re, acc_im);
            }
        }

        self.ring_head = if head + 1 == self.num_partitions {
            0
        } else {
            head + 1
        };

        self.fft_re[HALF_BINS] = 0.0;
        self.fft_im[HALF_BINS] = 0.0;
        for b in 1..HALF_BINS {
            self.fft_re[FFT_SIZE - b] = self.fft_re[b];
            self.fft_im[FFT_SIZE - b] = -self.fft_im[b];
        }

        fft(&mut self.fft_re, &mut self.fft_im, true);

        let gain_start = gains[0];
        let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
        for (i, (dst, &re)) in output[..BLOCK_SIZE]
            .iter_mut()
            .zip(&self.fft_re[BLOCK_SIZE..FFT_SIZE])
            .enumerate()
        {
            let gain = gain_start + gain_step * (i as f32);
            *dst = re * IFFT_SCALE * gain;
        }
    }
}

struct DspPool {
    sched: Mutex<DspSched>,
    cv: Condvar,
}

struct DspSched {
    ready: VecDeque<Arc<StreamInner>>,
    idle_workers: usize,
    shutdown: bool,
}

impl DspPool {
    fn new(worker_count: usize) -> (Arc<Self>, Vec<JoinHandle<()>>) {
        let pool = Arc::new(Self {
            sched: Mutex::new(DspSched {
                ready: VecDeque::new(),
                idle_workers: 0,
                shutdown: false,
            }),
            cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(worker_count);
        for i in 0..worker_count {
            let p = Arc::clone(&pool);
            match std::thread::Builder::new()
                .name(format!("larp DSP {i}"))
                .spawn(move || dsp_worker(p))
            {
                Ok(h) => workers.push(h),
                Err(e) => {
                    tracing::warn!(%e, worker = i, "failed to spawn DSP worker thread");
                }
            }
        }
        (pool, workers)
    }

    fn enqueue(&self, stream: Arc<StreamInner>) {
        let mut sched = self.sched.lock().unwrap_or_else(|e| e.into_inner());
        sched.ready.push_back(stream);
        if sched.idle_workers > 0 {
            self.cv.notify_one();
        }
    }
}

fn dsp_worker(pool: Arc<DspPool>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: raising this worker's own priority above normal (below the
        // title's time-critical mixer) so reverb blocks complete well within
        // the 21.3 ms 1-block pipeline budget.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    }
    loop {
        let stream = {
            let mut sched = pool.sched.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(s) = sched.ready.pop_front() {
                    break s;
                }
                if sched.shutdown {
                    return;
                }
                sched.idle_workers += 1;
                sched = pool.cv.wait(sched).unwrap_or_else(|e| e.into_inner());
                sched.idle_workers -= 1;
            }
        };

        let job = {
            let mut st = stream.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.pending.pop_front() {
                Some(job) => job,
                None => {
                    st.running = false;
                    stream.idle_cv.notify_all();
                    continue;
                }
            }
        };

        if job.output != 0 {
            if let Some(input) = job.input.as_deref() {
                let mut conv_guard = stream.convolution.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(conv) = conv_guard.as_mut() {
                    // SAFETY: `job.output` is the title's output buffer for this
                    // mono 1024-sample convolution block, valid until completion.
                    let output = unsafe {
                        std::slice::from_raw_parts_mut(job.output as *mut f32, BLOCK_SIZE)
                    };
                    conv.process(input, output, job.gains);
                }
            } else if job.silence_samples > 0 {
                // SAFETY: the title's output buffer holds `silence_samples` f32s.
                unsafe {
                    std::ptr::write_bytes(job.output as *mut f32, 0, job.silence_samples);
                }
            }
        }

        // SAFETY: `stream.status` stays allocated until `StreamInner::drop`,
        // which only runs after `XDspDeactivate` waits for `idle_cv`.
        // The release fence ensures output samples are visible before `completed`.
        unsafe {
            std::ptr::write_volatile(&mut (*stream.status).result, S_OK);
            fence(Ordering::Release);
            std::ptr::write_volatile(&mut (*stream.status).completed, job.ticket);
        }

        let requeue = {
            let mut st = stream.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pending.is_empty() {
                st.running = false;
                stream.idle_cv.notify_all();
                false
            } else {
                true
            }
        };
        if requeue {
            pool.enqueue(stream);
        }
    }
}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
    pool: Arc<DspPool>,
    workers: Vec<JoinHandle<()>>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

struct DspJob {
    ticket: u32,
    gains: [f32; 2],
    /// Defensively copied input block for mono 1024-sample convolution.
    input: Option<Box<[f32; BLOCK_SIZE]>>,
    /// Title output pointer stored as `usize` so `DspJob` is `Send`.
    output: usize,
    silence_samples: usize,
}

struct StreamQueueState {
    pending: VecDeque<DspJob>,
    running: bool,
}

struct StreamInner {
    /// Heap-allocated `Status` block owned by `StreamInner`; raw pointer avoids
    /// `&mut` aliasing while the title polls `completed` concurrently.
    status: *mut Status,
    /// Dedicated convolution state; only touched by the single worker that owns
    /// `state.running == true` (never contended with `XDspSubmitCommand`).
    convolution: Mutex<Option<ConvolutionState>>,
    state: Mutex<StreamQueueState>,
    idle_cv: Condvar,
}

// SAFETY: `status` is heap-allocated and accessed via volatile operations with
// a release fence before `completed` and freed only after workers drain.
unsafe impl Send for StreamInner {}
unsafe impl Sync for StreamInner {}

impl Drop for StreamInner {
    fn drop(&mut self) {
        // SAFETY: allocated with `Box::into_raw` in `XDspActivate`; all workers
        // and the title have finished with `status` by the time `StreamInner` drops.
        unsafe { drop(Box::from_raw(self.status)) };
    }
}

pub struct Stream {
    dsp: *mut Dsp,
    pool: Arc<DspPool>,
    frames: u32,
    channels: u32,
    has_convolution: bool,
    has_workers: bool,
    next_ticket: u32,
    inner: Arc<StreamInner>,
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    let worker_count = (max_streams as usize).clamp(1, 2);
    let (pool, workers) = DspPool::new(worker_count);
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        workers = workers.len(),
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
        pool,
        workers,
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    let dsp = unsafe { Box::from_raw(dsp) };
    {
        let mut sched = dsp.pool.sched.lock().unwrap_or_else(|e| e.into_inner());
        sched.shutdown = true;
    }
    dsp.pool.cv.notify_all();
    for worker in dsp.workers {
        let _ = worker.join();
    }
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    let (pool, has_workers) = {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
        (Arc::clone(&dsp.pool), !dsp.workers.is_empty())
    };
    let convolution = ConvolutionState::from_desc(desc);
    let has_convolution = convolution.is_some();
    let status_ptr = Box::into_raw(Box::new(Status {
        submitted: 0,
        completed: 0,
        reserved: 0,
        result: S_OK,
    }));
    let inner = Arc::new(StreamInner {
        status: status_ptr,
        convolution: Mutex::new(convolution),
        state: Mutex::new(StreamQueueState {
            pending: VecDeque::new(),
            running: false,
        }),
        idle_cv: Condvar::new(),
    });
    let new = Box::new(Stream {
        dsp,
        pool,
        frames: desc.frames,
        channels: desc.channels,
        has_convolution,
        has_workers,
        next_ticket: 0,
        inner,
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(status_ptr.cast_const());
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // Drain any in-flight DSP worker jobs before freeing the stream and its Status.
    {
        let mut st = stream.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.pending.is_empty() || st.running {
            st = stream
                .inner
                .idle_cv
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs asynchronously on the DSP worker pool; unsupported modes write silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };

    let next = stream.next_ticket.wrapping_add(1);
    stream.next_ticket = next;
    // SAFETY: `status` stays allocated until `XDspDeactivate` finishes.
    unsafe {
        std::ptr::write_volatile(&mut (*stream.inner.status).submitted, next);
    }

    let use_async_conv =
        stream.has_convolution && stream.has_workers && !command.output.is_null() && !command.input.is_null();

    if use_async_conv {
        let mut input_copy = Box::new([0.0f32; BLOCK_SIZE]);
        // SAFETY: mono 1024-sample convolution stream; title provides one `BLOCK_SIZE` block.
        let src = unsafe { std::slice::from_raw_parts(command.input, BLOCK_SIZE) };
        input_copy.copy_from_slice(src);
        let job = DspJob {
            ticket: next,
            gains: command.gains,
            input: Some(input_copy),
            output: command.output as usize,
            silence_samples: 0,
        };
        let need_sched = {
            let mut st = stream.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.push_back(job);
            if !st.running {
                st.running = true;
                true
            } else {
                false
            }
        };
        if need_sched {
            stream.pool.enqueue(Arc::clone(&stream.inner));
        }
    } else {
        // Check if this stream already has async work in flight; if so, queue
        // completion behind it so `status.completed` never overtakes an earlier ticket.
        let queued_behind = if stream.has_workers {
            let mut st = stream.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.running || !st.pending.is_empty() {
                let silence_samples = if command.output.is_null() {
                    0
                } else {
                    (stream.frames * stream.channels) as usize
                };
                st.pending.push_back(DspJob {
                    ticket: next,
                    gains: command.gains,
                    input: None,
                    output: command.output as usize,
                    silence_samples,
                });
                true
            } else {
                false
            }
        } else {
            false
        };

        if !queued_behind {
            if !command.output.is_null() {
                if stream.has_convolution && !command.input.is_null() {
                    let mut conv_guard =
                        stream.inner.convolution.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(conv) = conv_guard.as_mut() {
                        // SAFETY: mono 1024-sample convolution stream.
                        let (input, output) = unsafe {
                            (
                                std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                                std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                            )
                        };
                        conv.process(input, output, command.gains);
                    }
                } else {
                    let samples = (stream.frames * stream.channels) as usize;
                    // SAFETY: the title's output buffer holds one block of the stream.
                    unsafe { std::ptr::write_bytes(command.output, 0, samples) };
                }
            }
            // SAFETY: the status block is read by title code on other threads;
            // the release fence ensures output samples are visible before `completed`.
            unsafe {
                std::ptr::write_volatile(&mut (*stream.inner.status).result, S_OK);
                fence(Ordering::Release);
                std::ptr::write_volatile(&mut (*stream.inner.status).completed, next);
            }
        }
    }

    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
        StreamDesc {
            kind,
            options: 0,
            frames,
            channels,
            ir_floats: ir.len() as u32,
            ir: if ir.is_empty() {
                std::ptr::null()
            } else {
                ir.as_ptr()
            },
        }
    }

    #[test]
    fn convolution_bin_scale_and_gain_ramp() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("mono 1024 convolution");

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&input, &mut output, [0.25, 0.75]);

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                    * IFFT_SCALE
                    * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: got {sample}, expected {expected}"
            );
        }
    }

    #[test]
    fn ir_sentinel_skips_final_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE] = f32::from_bits(IR_SENTINEL);
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("1 valid partition remains");
        assert_eq!(conv.num_partitions, 1);

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![1.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        let mut only_sentinel = vec![0.0f32; FFT_SIZE];
        only_sentinel[0] = f32::from_bits(IR_SENTINEL);
        let empty_desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &only_sentinel);
        assert!(ConvolutionState::from_desc(&empty_desc).is_none());
    }

    #[test]
    fn spectrum_ring_delays_by_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("2-partition convolution");

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos() * IFFT_SCALE;
            assert!(
                (sample - expected).abs() < 1e-5,
                "delayed sample {i}: got {sample}, expected {expected}"
            );
        }

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        for (kind, channels) in [(CONVOLUTION, 2), (2, 1)] {
            let desc = make_desc(kind, BLOCK_SIZE as u32, channels, &[]);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(
                XDspActivate(dsp, &desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = BLOCK_SIZE * channels as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output.iter().all(|&s| s == 0.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn fft_roundtrip_and_multi_partition_wrap_match_reference() {
        let mut re = [0.0f32; FFT_SIZE];
        let mut im = [0.0f32; FFT_SIZE];
        let orig_re: [f32; FFT_SIZE] = std::array::from_fn(|i| ((i * 17) as f32 * 0.031).sin());
        let orig_im: [f32; FFT_SIZE] = std::array::from_fn(|i| ((i * 11) as f32 * 0.019).cos() * 0.5);
        re.copy_from_slice(&orig_re);
        im.copy_from_slice(&orig_im);

        fft(&mut re, &mut im, false);
        fft(&mut re, &mut im, true);
        let inv_n = 1.0 / (FFT_SIZE as f32);
        for i in 0..FFT_SIZE {
            let err_re = (re[i] * inv_n - orig_re[i]).abs();
            let err_im = (im[i] * inv_n - orig_im[i]).abs();
            assert!(err_re < 1e-4 && err_im < 1e-4, "roundtrip mismatch at {i}: {err_re}, {err_im}");
        }

        // 3 partitions: process 5 blocks so ring_head wraps completely twice and exercises split_at.
        let partitions = 3usize;
        let ir: Vec<f32> = (0..partitions * FFT_SIZE)
            .map(|i| ((i % 97) as f32 - 48.0) * 0.002)
            .collect();
        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("3-partition convolution");

        let mut ref_ring_re = vec![0.0f32; partitions * HALF_BINS];
        let mut ref_ring_im = vec![0.0f32; partitions * HALF_BINS];
        for step in 0..5usize {
            let input: Vec<f32> = (0..BLOCK_SIZE)
                .map(|i| (((step * BLOCK_SIZE + i) as f32) * 0.07).sin() * 0.5)
                .collect();
            let mut got = vec![0.0f32; BLOCK_SIZE];
            conv.process(&input, &mut got, [0.5, 1.0]);

            let mut x_re = [0.0f32; FFT_SIZE];
            let mut x_im = [0.0f32; FFT_SIZE];
            x_re[..BLOCK_SIZE].copy_from_slice(&input);
            fft(&mut x_re, &mut x_im, false);
            let head = step % partitions;
            ref_ring_re[head * HALF_BINS..(head + 1) * HALF_BINS].copy_from_slice(&x_re[..HALF_BINS]);
            ref_ring_im[head * HALF_BINS..(head + 1) * HALF_BINS].copy_from_slice(&x_im[..HALF_BINS]);

            x_re.fill(0.0);
            x_im.fill(0.0);
            for k in 0..partitions {
                let slot = (head + partitions - k) % partitions;
                for b in 0..HALF_BINS {
                    let xr = ref_ring_re[slot * HALF_BINS + b];
                    let xi = ref_ring_im[slot * HALF_BINS + b];
                    let ir_re = ir[k * FFT_SIZE + 2 * b];
                    let ir_im = ir[k * FFT_SIZE + 2 * b + 1];
                    x_re[b] += xr * ir_re - xi * ir_im;
                    x_im[b] += xr * ir_im + xi * ir_re;
                }
            }
            for b in 1..HALF_BINS {
                x_re[FFT_SIZE - b] = x_re[b];
                x_im[FFT_SIZE - b] = -x_im[b];
            }
            fft(&mut x_re, &mut x_im, true);
            for i in 0..BLOCK_SIZE {
                let gain = 0.5 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
                let expected = x_re[BLOCK_SIZE + i] * IFFT_SCALE * gain;
                assert!(
                    (got[i] - expected).abs() < 1e-4,
                    "step {step} sample {i}: got {}, expected {expected}",
                    got[i]
                );
            }
        }
    }

    #[test]
    fn async_convolution_publishes_completion_and_matches_sync() {
        let mut ir = vec![0.0f32; 4 * FFT_SIZE];
        ir[2 * 4] = 1.0;
        ir[FFT_SIZE + 2 * 7] = 0.5;
        ir[2 * FFT_SIZE + 2 * 11] = -0.25;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut ref_conv = ConvolutionState::from_desc(&desc).expect("reference convolution");

        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                dsp_mem.as_mut_ptr().cast(),
                dsp_mem.len() as u32,
                2,
                8,
                2,
                &mut dsp,
            ),
            S_OK
        );

        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);

        let mut input = vec![0.0f32; BLOCK_SIZE];
        for (i, s) in input.iter_mut().enumerate() {
            *s = ((i as f32) * 0.13).sin() * 0.5;
        }
        let mut out_async = vec![0.0f32; BLOCK_SIZE];
        let mut out_sync = vec![0.0f32; BLOCK_SIZE];

        for block in 1u32..=5 {
            let gains = [0.25 * block as f32, 0.25 * (block + 1) as f32];
            ref_conv.process(&input, &mut out_sync, gains);
            let cmd = Command {
                gains,
                input: input.as_ptr(),
                output: out_async.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, block);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                // SAFETY: `status_ptr` stays valid until `XDspDeactivate`.
                let completed = unsafe { std::ptr::read_volatile(&(*status_ptr).completed) };
                if completed >= block {
                    fence(Ordering::Acquire);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for DSP block {block}"
                );
                std::thread::yield_now();
            }
            for i in 0..BLOCK_SIZE {
                assert!(
                    (out_async[i] - out_sync[i]).abs() < 1e-6,
                    "block {block} sample {i}: async={} sync={}",
                    out_async[i],
                    out_sync[i]
                );
            }
        }

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn mac_partition_matches_scalar_reference() {
        let x_re: Vec<f32> = (0..HALF_BINS).map(|i| ((i as f32) * 0.07).sin()).collect();
        let x_im: Vec<f32> = (0..HALF_BINS).map(|i| ((i as f32) * 0.11).cos()).collect();
        let ir_re: Vec<f32> = (0..HALF_BINS).map(|i| ((i as f32) * 0.19).cos() * 0.5).collect();
        let ir_im: Vec<f32> = (0..HALF_BINS).map(|i| ((i as f32) * 0.23).sin() * 0.5).collect();
        let mut scalar_re = [0.25f32; HALF_BINS];
        let mut scalar_im = [-0.5f32; HALF_BINS];
        let mut fast_re = scalar_re;
        let mut fast_im = scalar_im;

        mac_partition_scalar(&x_re, &x_im, &ir_re, &ir_im, &mut scalar_re, &mut scalar_im);
        mac_partition(&x_re, &x_im, &ir_re, &ir_im, &mut fast_re, &mut fast_im);

        for b in 0..HALF_BINS {
            assert!(
                (fast_re[b] - scalar_re[b]).abs() < 1e-6
                    && (fast_im[b] - scalar_im[b]).abs() < 1e-6,
                "bin {b}: fast=({}, {}) scalar=({}, {})",
                fast_re[b],
                fast_im[b],
                scalar_re[b],
                scalar_im[b]
            );
        }
    }
}
