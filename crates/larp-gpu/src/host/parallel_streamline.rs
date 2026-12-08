//! Host-side queue ownership and presentation for Parallel Streamline.
//! Only the explicit startup backend option creates this queue or uses this
//! presenter. Normal host submissions keep their upstream implementation.

use super::*;
use crate::slfg::parallel;

struct CopySubmission {
    recording: u64,
    index: u32,
    source_compute_fence: u64,
    graphics_fence: u64,
}

struct QueueState {
    sent: u64,
    consumed: [u64; 8],
    copy: Option<CopySubmission>,
}

struct PresentQueue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    state: Mutex<QueueState>,
}

static PRESENT_QUEUE: OnceLock<PresentQueue> = OnceLock::new();

pub(crate) fn configured() -> bool {
    PRESENT_QUEUE.get().is_some() && crate::slfg::ready()
}

/// The SDK's native queue is used only by the swap chain. Failure to
/// create the independent graphics queue leaves the original serial
/// Streamline backend intact.
pub(super) fn render_queue(device: &ID3D12Device, queue: ID3D12CommandQueue) -> ID3D12CommandQueue {
    if !parallel::selected() {
        return queue;
    }
    let separate = unsafe {
        device.CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default()
        }).and_then(|graphics| device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
            .map(|fence| (graphics, fence)))
    };
    match separate {
        Ok((graphics, fence)) => {
            if PRESENT_QUEUE.set(PresentQueue {
                queue, fence,
                state: Mutex::new(QueueState { sent: 0, consumed: [0; 8], copy: None }),
            }).is_err() {
                fail(format_args!("Parallel Streamline: presenting queue was initialized twice"));
            }
            tracing::info!("Parallel Streamline: dedicated presenting queue");
            graphics
        }
        Err(error) => {
            tracing::warn!(%error, "Parallel Streamline: separate queue unavailable; using serial Streamline");
            queue
        }
    }
}

fn present_queue() -> &'static PresentQueue {
    PRESENT_QUEUE.get().expect("parallel presenting queue initialized")
}

fn completed(fence: &ID3D12Fence) -> u64 {
    let value = unsafe { fence.GetCompletedValue() };
    if value == u64::MAX {
        fail(format_args!("Parallel Streamline: device removed while reading a fence"));
    }
    value
}

fn wait_queue(queue: &ID3D12CommandQueue, fence: &ID3D12Fence, value: u64) {
    if value != 0 && completed(fence) < value {
        if let Err(error) = unsafe { queue.Wait(fence, value) } {
            fail(format_args!("Parallel Streamline: queue wait failed ({error})"));
        }
    }
}

pub(crate) fn wait_cpu(fence: &ID3D12Fence, value: u64) {
    if value != 0 && completed(fence) < value {
        if let Err(error) = unsafe { fence.SetEventOnCompletion(value, HANDLE::default()) } {
            fail(format_args!("Parallel Streamline: fence drain failed ({error})"));
        }
        if completed(fence) < value {
            fail(format_args!("Parallel Streamline: incomplete fence after drain"));
        }
    }
}

fn begin_copy(list: &HostList, index: u32, source_compute_fence: u64) {
    let mut state = present_queue().state.lock().unwrap_or_else(|e| e.into_inner());
    debug_assert!(state.copy.is_none());
    state.copy = Some(CopySubmission { recording: list.id(), index, source_compute_fence, graphics_fence: 0 });
}

// Called under the existing submission lock immediately before the present
// copy goes to the graphics queue, never while calling DXGI Present.
pub(super) fn before_copy(host: &Host, list: &HostList) {
    let p = present_queue();
    let state = p.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(copy) = state.copy.as_ref().filter(|copy| copy.recording == list.id()) else { return };
    let consumed = state.consumed[copy.index as usize];
    wait_queue(&host.queues[crate::queues::GRAPHICS], &p.fence, consumed);
    wait_queue(&host.queues[crate::queues::GRAPHICS], &host.fences[crate::queues::COMPUTE], copy.source_compute_fence);
}

pub(super) fn after_copy(list: &HostList, fence: u64) {
    let mut state = present_queue().state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(copy) = state.copy.as_mut().filter(|copy| copy.recording == list.id()) {
        copy.graphics_fence = fence;
    }
}

fn finish_copy() -> u64 {
    let copy = present_queue().state.lock().unwrap_or_else(|e| e.into_inner()).copy.take()
        .expect("parallel present copy");
    copy.graphics_fence
}

fn handoff(host: &Host, graphics: u64, compute: u64) {
    let p = present_queue();
    wait_queue(&p.queue, &host.fences[crate::queues::GRAPHICS], graphics);
    wait_queue(&p.queue, &host.fences[crate::queues::COMPUTE], compute);
}

fn complete(index: u32) -> (ID3D12Fence, u64) {
    let p = present_queue();
    let mut state = p.state.lock().unwrap_or_else(|e| e.into_inner());
    state.sent += 1;
    let value = state.sent;
    if let Err(error) = unsafe { p.queue.Signal(&p.fence, value) } {
        fail(format_args!("Parallel Streamline: presenting queue signal failed ({error})"));
    }
    state.consumed[index as usize] = value;
    (p.fence.clone(), value)
}

fn drain(_host: &Host) {
    let p = present_queue();
    let mut state = p.state.lock().unwrap_or_else(|e| e.into_inner());
    wait_cpu(&p.fence, state.sent);
    state.consumed.fill(0);
    state.copy = None;
    drop(state);
    // The SDK input reader can have a different fence than the present queue.
    parallel::drain_inputs();
    crate::slfg::resizing();
    parallel::reset_history();
}

pub(super) fn submitted(list: &HostList, queue: usize, fence: u64) {
    let compute_fence = if queue == crate::queues::COMPUTE { fence } else { 0 };
    crate::dlssfg::parallel::submitted(list, compute_fence);
    crate::hudless::parallel::submitted(list, compute_fence);
}

pub(super) fn discard(list: &HostList) {
    crate::dlssfg::parallel::discard(list);
    crate::hudless::parallel::discard(list);
}

fn sweep_idle() {
    static SWEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    if now.saturating_sub(SWEPT.load(Ordering::Relaxed)) >= 1000 {
        SWEPT.store(now, Ordering::Relaxed);
        crate::dlssfg::parallel::sweep_idle(now);
        crate::hudless::parallel::sweep_idle(now);
        parallel::sweep_idle(now);
    }
}

struct Attempt(bool);

impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.0 {
            crate::dlssfg::parallel::clear_streamline_history();
        }
    }
}

impl Host {
    pub(super) fn present_parallel(
        &self,
        shown: &crate::resource::HostTexture,
        overlays: &[std::sync::Arc<crate::resource::HostTexture>],
        frame: u64,
    ) -> Option<bool> {
        let _zone = larp_tracy::zone!("parallel Streamline: copy and Present");
        parallel::reap_inputs();
        sweep_idle();
        // Capture the already-submitted frame as one presentation attempt.
        // A later format or window failure must not leave its inputs behind.
        let (frame_inputs, captured) = {
            let _submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
            (crate::dlssfg::parallel::take(), crate::hudless::parallel::presented(&shown.texture))
        };
        let mut attempt = Attempt(false);
        let texture = &shown.texture;
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let Some(format) = swap_format(desc.Format) else {
            tracing::warn!(format = desc.Format.0, "present: a picture of this format cannot be presented");
            return None;
        };
        // The planes laid over the first, each with the format it is read
        // in: its own as the window has it.
        let over: Vec<(&crate::resource::HostTexture, DXGI_FORMAT, u32, u32)> = overlays
            .iter()
            .filter_map(|plane| {
                // SAFETY: a live resource.
                let of = unsafe { plane.texture.GetDesc() };
                let Some(viewed) = swap_format(of.Format) else {
                    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::warn!(format = of.Format.0, "present: a plane of this format is not shown (said once)");
                    }
                    return None;
                };
                Some((&**plane, viewed, of.Width as u32, of.Height))
            })
            .collect();
        let own = (desc.Width as u32, desc.Height);
        let (width, height) = crate::output_mode::for_planes(own, over.iter().map(|p| (p.2, p.3)));
        if larp_core::NATIVE_OUTPUT.get() == Some(&own) {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| println!("resolution     title presented a {}x{} primary plane", own.0, own.1));
        }
        // The first plane is copied where it has the picture's size and no
        // exposure adjustment is active; otherwise it is drawn through `planes`.
        let whole = own == (width, height)
            && !crate::planes::exposure_active()
            && crate::planes::aspect_viewport([width, height]).is_none();
        if !over.is_empty() {
            static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    first = ?own,
                    over = ?over.iter().map(|plane| (plane.2, plane.3)).collect::<Vec<_>>(),
                    picture = ?(width, height),
                    frame,
                    "present: the title presents more than one plane; the later ones are blended over the first"
                );
            }
        }
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        // The window the swap chain was made for can be destroyed after it
        // (#1325: the title's first window went at frame 3 and another took
        // its place). Presents to a dead window show nothing, so the visible
        // one stayed white: make the swap chain again for the current window.
        if let Some(p) = presenter.as_ref()
            && !window_alive(p.hwnd)
        {
            tracing::warn!(
                hwnd = format_args!("{:p}", p.hwnd.0),
                frame,
                "swap chain: its window was destroyed; making it again for the title's current window"
            );
            // As before a resize: nothing of ours still holds a back buffer.
            settle_now(WHY_SYNC);
            crate::dlssfg::before_resize();
            drain(self);
            // Not the window shown in any more: until a swap chain is made
            // for another, the helpers that read it find none.
            SHOWN_IN.store(0, Ordering::Release);
            *presenter = None;
        }
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "swap chain: not made");
                    None
                }
            };
            // The upstream factory falls back to a native swap chain on a
            // proxy failure and clears FG_READY. Stop using the optional
            // backend immediately, including for the current present.
            if !configured() {
                let made = presenter.is_some();
                drop(presenter);
                drop(frame_inputs);
                drop(captured);
                parallel::reset_history();
                parallel::release_caches();
                tracing::warn!("Parallel Streamline: swap chain proxy unavailable; returning to larp's native presentation");
                // present_begin deferred the marker while the parallel
                // queue was active. The ordinary present_end will close it.
                crate::reflex::parallel_present_begin(crate::reflex::presenting());
                return if made { self.present(shown, overlays, frame) } else { None };
            }
        }
        let p = presenter.as_mut()?;
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::dlssfg::before_resize();
            drain(self);
            // SAFETY: no back buffer is held; every submission was waited for.
            let resized = unsafe {
                p.swap_chain
                    .ResizeBuffers(buffers(), width, height, format, swap_chain_flags())
            };
            match resized {
                Ok(()) => {
                    (p.width, p.height, p.format) = (width, height, format);
                    crate::hdr::apply_swap_chain(&p.swap_chain, format);
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "swap chain: buffers made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain: not resized");
                    return None;
                }
            }
        }
        // Frame generation shows the frame itself, behind the frames it
        // generates before it, unless the frame is read back at once.
        let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame);
        let streamline = crate::slfg::live();
        let reflex_frame = crate::reflex::presenting();
        let inputs = crate::dlssfg::parallel::for_streamline(
            parallel::wanted() && reflex_frame != 0, frame_inputs);
        let want_hudless = inputs.is_some() && (!over.is_empty() || captured.is_some());
        // MRT draws all three outputs in one pass. Only this backend
        // replaces a direct copy with a shader draw for that case.
        let whole = whole && !(want_hudless && over.len() == 1);
        // SAFETY: our swap chain, list and a live source texture.
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
                return None;
            };
            // Sent ahead ([`late`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            let mut air = 0;
            let slot = if late() && !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                air = p.ahead.iter().filter(|(_, flown)| *flown > finished).count() as u64;
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            let list = &copy.list;
            // Its card time under its own name; it goes with the
            // submission made of it below (`crate::cardzones::layer`).
            crate::cardzones::layer(list, false, "layer: the present's copy");
            let reads = if whole { crate::barriers::ACCESS_COPY_SOURCE } else { crate::barriers::ACCESS_SHADER_RESOURCE };
            let (mut read, mut unread) = crate::barriers::bracket(shown, reads);
            for plane in &over {
                let (there, from) = crate::barriers::bracket(plane.0, crate::barriers::ACCESS_SHADER_RESOURCE);
                read.extend(there);
                unread.extend(from);
            }
            crate::barriers::record_textures(list, &read);
            // The picture: the first plane, then the others over it. With
            // planes drawn, a saved frame is read from the picture.
            let drawn = !whole || !over.is_empty();
            let mut hudless = None;
            let mut ui_alpha = None;
            let mut ui_color = None;
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                list.ResourceBarrier(&[transition(&back, *state, next)]);
                *state = next;
            };
            if whole {
                to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                list.CopyResource(&back, texture);
            }
            if drawn {
                to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                if want_hudless && over.len() == 1 {
                    if let Some((scene, alpha)) = parallel::record_mrt(
                        self, copy, &back, [width, height], format, texture,
                        &over[0].0.texture, over[0].1,
                    ) {
                        hudless = Some(scene);
                        ui_alpha = Some(alpha);
                    }
                }
                if hudless.is_none() {
                    if !whole {
                        crate::planes::record(self, list, &back, [width, height], format, texture, format, false);
                    }
                    for plane in &over {
                        crate::planes::record(self, list, &back, [width, height], format, &plane.0.texture, plane.1, true);
                    }
                }
            }
            let capture = crate::capture::wanted(frame)
                .then(|| {
                    if drawn {
                        to(&mut state, D3D12_RESOURCE_STATE_COPY_SOURCE);
                        crate::capture::read_back(&self.device, list, &back)
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            let overlay_shown = crate::overlay::shown();
            let (to_overlay, to_present) = present_back_end_transitions(state, overlay_shown);
            if let Some((before, after)) = to_overlay {
                debug_assert_eq!(before, state);
                list.ResourceBarrier(&[transition(&back, before, after)]);
            }
            // The layer's panel over the frame, if one shows.
            let overlay =
                if overlay_shown { crate::overlay::record(self, list, &back, format, width, height) } else { None };
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() { None } else { crate::capture::probe(&self.device, list, texture) };
            // Diagnostics: rows for the pass recorder's flash detector.
            #[cfg(feature = "diagnostics")]
            let rows = crate::passrec::rows(list, texture, frame);
            crate::barriers::record_textures(list, &unread);
            let mut capture_read_fence = 0;
            if want_hudless && hudless.is_none() {
                if over.is_empty() {
                    if let Some(captured) = &captured {
                        let bare = captured.capture.texture.as_ref();
                        let desc = bare.GetDesc();
                        if (desc.Width, desc.Height) == (u64::from(width), height)
                            && desc.Format == format && !crate::planes::exposure_active()
                            && crate::planes::aspect_viewport([width, height]).is_none()
                        {
                            hudless = Some(parallel::TaggedTexture::capture(captured.capture.clone()));
                        } else if let Some(viewed) = swap_format(desc.Format) {
                            let rest = crate::hudless::parallel::REST;
                            list.ResourceBarrier(&[transition(bare, rest, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)]);
                            hudless = parallel::record_scene(self, copy, [width, height], format, bare, viewed);
                            list.ResourceBarrier(&[transition(bare, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, rest)]);
                            copy.hold(Box::new(captured.capture.clone()));
                            capture_read_fence = captured.compute_fence;
                        }
                    }
                } else if own == (width, height) && !crate::planes::exposure_active()
                    && crate::planes::aspect_viewport([width, height]).is_none()
                {
                    hudless = parallel::snapshot(copy, shown);
                } else {
                    let (read, unread) = crate::barriers::bracket(shown, crate::barriers::ACCESS_SHADER_RESOURCE);
                    crate::barriers::record_textures(list, &read);
                    hudless = parallel::record_scene(self, copy, [width, height], format, texture, format);
                    crate::barriers::record_textures(list, &unread);
                }
            }
            // SDR's full-size, unletterboxed UI may be tagged as color +
            // alpha when the optional MRT draw could not produce R8 alpha.
            if want_hudless && ui_alpha.is_none() && over.len() == 1 && !crate::hdr::hdr_active()
                && (over[0].2, over[0].3) == (width, height)
                && crate::planes::aspect_viewport([width, height]).is_none()
                && (crate::hud_layout::active()
                    || larp_core::NATIVE_OUTPUT.get() != Some(&(width, height))
                    || u64::from(width) * 9 == u64::from(height) * 16)
            {
                ui_color = parallel::snapshot(copy, over[0].0);
            }
            if let Some((before, after)) = to_present {
                list.ResourceBarrier(&[transition(&back, before, after)]);
            }
            crate::cardzones::layer_close(list);
            copy.close();
            if streamline {
                begin_copy(copy, index, capture_read_fence);
            }
            let flown = match slot {
                Some(i) => {
                    let textures = std::iter::once(std::ptr::from_ref(shown) as usize)
                        .chain(over.iter().map(|plane| std::ptr::from_ref(plane.0) as usize));
                    let flown = self.execute_own(copy, textures);
                    p.ahead[i].1 = flown;
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    0
                }
            };
            if streamline {
                let graphics = finish_copy();
                let compute = inputs.as_ref().map_or(0, |input| input.compute_fence);
                let hud_compute = if hudless.is_some() && over.is_empty() {
                    captured.as_ref().map_or(0, |capture| capture.compute_fence)
                } else { 0 };
                handoff(self, graphics, compute.max(hud_compute));
            }
            #[cfg(feature = "diagnostics")]
            crate::passrec::rows_sent(rows, flown);
            if let Some(panel) = overlay {
                // Until the list that copies from it has run.
                retire(panel);
            }
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            {
                let _zone = larp_tracy::zone!("swap chain Present");
                if streamline {
                    parallel::before_present(reflex_frame, [width, height], inputs, hudless, ui_color, ui_alpha);
                }
                crate::reflex::parallel_present_begin(reflex_frame);
                let called = std::time::Instant::now();
                let result = p.swap_chain.Present(0, present_flags());
                let elapsed = called.elapsed();
                crate::reflex::parallel_present_end(reflex_frame);
                presented(result);
                if streamline {
                    parallel::after_present(result.is_ok(), complete(index), elapsed);
                }
                attempt.0 = result.is_ok() && streamline;
                if flown != 0 {
                    present_ahead(flown, air, elapsed);
                }
            }
            p.meter.frame(p.hwnd);
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

}
