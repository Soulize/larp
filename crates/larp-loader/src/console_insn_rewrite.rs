//! Load-time binary rewriting of console-only x86-64 instructions to native
//! host code.
//!
//! Xbox Series X|S binaries are compiled for Zen 2 and emit instructions that
//! other x86-64 processors (notably Intel CPUs and older AMD chips) lack:
//! `clzero` (alone and in cache-line zeroing loops), SSE4a `insertq`/`extrq`,
//! `monitorx`/`mwaitx`, and `clwb`. Left untouched, every execution on a host
//! without the instruction raises an illegal-instruction (`#UD`) exception
//! that round-trips through the Windows kernel into [`crate::console_insn`].
//!
//! Before any title thread runs, [`patch_image`] checks host CPUID features:
//! on a host that natively supports every instruction (such as AMD Zen 2+),
//! nothing is scanned or modified. Otherwise, executable sections of the
//! mapped image are scanned once and missing instructions are rewritten in
//! place or redirected through near (±2 GiB) native x86-64 stubs (using AVX
//! 256-bit or SSE2 128-bit stores for `clzero`, native GPR bitfield ops for
//! `insertq`/`extrq`, NOPs/`pause` for `monitorx`/`mwaitx`, and short jumps
//! for `clwb`). Any site that cannot be safely verified or patched stays
//! untouched and continues to fall back to [`crate::console_insn::emulate`].

use std::collections::{HashMap, HashSet};

use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, FlowControl, Instruction, OpKind, Register};

#[cfg(all(windows, target_arch = "x86_64"))]
use larp_pe::ImageInfo;

/// Cache-line size zeroed by `clzero`.
const LINE: u64 = 64;
/// Executable section flag (`IMAGE_SCN_MEM_EXECUTE`).
#[cfg(all(windows, target_arch = "x86_64"))]
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
/// Alignment between generated native stubs in the near code block.
const STUB_ALIGN: usize = 16;

/// Host x86-64 instruction features relevant to console-instruction rewriting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostFeatures {
    pub(crate) clzero: bool,
    pub(crate) sse4a: bool,
    pub(crate) monitorx: bool,
    pub(crate) clwb: bool,
    pub(crate) avx: bool,
}

impl HostFeatures {
    /// Queries host CPUID and OS XSAVE support.
    #[cfg(target_arch = "x86_64")]
    #[allow(unused_unsafe)] // `__cpuid` / `__cpuid_count` became safe in Rust 1.94 (MSRV 1.88).
    pub(crate) fn detect() -> Self {
        use std::arch::x86_64::{__cpuid, __cpuid_count};
        // SAFETY: CPUID is always available on x86-64.
        let (max_basic, max_ext) = unsafe { (__cpuid(0).eax, __cpuid(0x8000_0000).eax) };
        let clzero = max_ext >= 0x8000_0008
            // SAFETY: leaf 0x8000_0008 is supported per `max_ext`.
            && (unsafe { __cpuid(0x8000_0008) }.ebx & (1 << 0)) != 0;
        let (sse4a, monitorx) = if max_ext >= 0x8000_0001 {
            // SAFETY: leaf 0x8000_0001 is supported per `max_ext`.
            let ecx = unsafe { __cpuid(0x8000_0001) }.ecx;
            ((ecx & (1 << 6)) != 0, (ecx & (1 << 29)) != 0)
        } else {
            (false, false)
        };
        let clwb = max_basic >= 7
            // SAFETY: leaf 7 subleaf 0 is supported per `max_basic`.
            && (unsafe { __cpuid_count(7, 0) }.ebx & (1 << 24)) != 0;
        // `is_x86_feature_detected!("avx")` also checks OSXSAVE / XGETBV YMM state.
        let avx = std::is_x86_feature_detected!("avx");
        Self {
            clzero,
            sse4a,
            monitorx,
            clwb,
            avx,
        }
    }

    /// True if at least one rewritable console instruction is missing on this CPU.
    pub(crate) fn needs_any(self) -> bool {
        !self.clzero || !self.sse4a || !self.monitorx || !self.clwb
    }
}

/// Summary of rewritten sites in a single mapped image.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PatchReport {
    pub(crate) zero_loops: usize,
    pub(crate) clzero_single: usize,
    pub(crate) insertq: usize,
    pub(crate) extrq: usize,
    pub(crate) monitorx: usize,
    pub(crate) mwaitx: usize,
    pub(crate) clwb: usize,
}

impl PatchReport {
    pub(crate) fn total(self) -> usize {
        self.zero_loops
            + self.clzero_single
            + self.insertq
            + self.extrq
            + self.monitorx
            + self.mwaitx
            + self.clwb
    }
}

/// A verified rewrite planned inside an executable section.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedPatch {
    /// Byte offset from the start of the section.
    offset: usize,
    /// Total bytes overwritten in the section.
    len: usize,
    kind: PatchKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchKind {
    /// `clzero; add rax, 0x40; cmp rax, <limit>; jb start`
    ZeroLoopRax { limit: u8 },
    /// `mov rax, <ptr>; add <ptr>, 0x40; clzero; cmp <ptr>, <limit>; jb start`
    ZeroLoopPtr { ptr: u8, limit: u8 },
    /// Standalone `clzero` followed immediately by one non-branching,
    /// RIP-independent instruction inside the same verified `.pdata` function.
    ClzeroWithTail { tail: Vec<u8> },
    /// `insertq xmm_dst, xmm_src, imm8, imm8`
    InsertqImm {
        dst: u8,
        src: u8,
        field_len: u8,
        field_index: u8,
    },
    /// `extrq xmm_dst, imm8, imm8`
    ExtrqImm {
        dst: u8,
        field_len: u8,
        field_index: u8,
    },
    /// `monitorx` (3 or 4 bytes) -> NOPs in place.
    Monitorx,
    /// `mwaitx` (3 bytes) -> `pause; nop` in place.
    Mwaitx,
    /// `clwb` (4..=15 bytes) -> `jmp rel8` over the instruction in place.
    Clwb,
}

/// Deduplication key for `call`-invoked pure-register stubs (`insertq`/`extrq`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SharedStubKey {
    InsertqImm {
        dst: u8,
        src: u8,
        field_len: u8,
        field_index: u8,
    },
    ExtrqImm {
        dst: u8,
        field_len: u8,
        field_index: u8,
    },
}

/// Decoded facts for a single `.pdata` function, cached while scanning a section.
struct FuncInfo {
    /// Exact instruction start RVAs mapped to `(instruction, byte_len)`.
    insns: HashMap<u32, Instruction>,
    /// All direct branch targets inside this function (RVAs).
    branch_targets: HashSet<u32>,
}

/// Whether load-time console-instruction rewriting is enabled.
/// Defaults to ON; set `LARP_PATCH_CONSOLE_INSNS=0` (or `off`/`false`/`no`) to disable.
fn rewriting_enabled() -> bool {
    parse_enabled(std::env::var_os("LARP_PATCH_CONSOLE_INSNS").as_deref())
}

fn parse_enabled(value: Option<&std::ffi::OsStr>) -> bool {
    match value {
        None => true,
        Some(v) => v.to_str().map(str::trim).is_none_or(|s| {
            !(s == "0"
                || s.eq_ignore_ascii_case("off")
                || s.eq_ignore_ascii_case("false")
                || s.eq_ignore_ascii_case("no"))
        }),
    }
}

/// Rewrites missing console-only instructions in a mapped PE image before any
/// code in that image runs.
///
/// On CPUs that natively support all console instructions (e.g. AMD Zen 2+),
/// this returns immediately without touching the image. Any site that cannot
/// be safely rewritten falls back to [`crate::console_insn::emulate`].
///
/// # Safety
/// `base` is the mapped image described by `info`, hooks/relocations have
/// finished, and no thread is executing code inside this image yet.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) unsafe fn patch_image(base: usize, info: &ImageInfo) -> PatchReport {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let features = HostFeatures::detect();
    if !features.needs_any() {
        return PatchReport::default();
    }
    if !rewriting_enabled() {
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!(
                "console instructions: load-time rewriting disabled (LARP_PATCH_CONSOLE_INSNS=0)"
            );
        }
        return PatchReport::default();
    }

    // SAFETY: `base` is a mapped PE32+ image per contract.
    let pdata = unsafe { crate::relocate::pdata_functions(base) }.unwrap_or_default();

    struct SectionPlan {
        start: usize,
        len: usize,
        patches: Vec<PlannedPatch>,
    }

    let mut sections: Vec<SectionPlan> = Vec::new();
    let mut total_stub_bytes = 0usize;
    let mut shared_seen: HashSet<SharedStubKey> = HashSet::new();

    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0 && s.virtual_size > 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        // SAFETY: mapped executable section of the image, no title thread running.
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let patches = plan_section(code, section.rva, &pdata, features);
        if patches.is_empty() {
            continue;
        }
        for p in &patches {
            let est = match &p.kind {
                PatchKind::ZeroLoopRax { .. }
                | PatchKind::ZeroLoopPtr { .. }
                | PatchKind::ClzeroWithTail { .. } => 96,
                PatchKind::InsertqImm {
                    dst,
                    src,
                    field_len,
                    field_index,
                } => {
                    let key = SharedStubKey::InsertqImm {
                        dst: *dst,
                        src: *src,
                        field_len: *field_len,
                        field_index: *field_index,
                    };
                    if shared_seen.insert(key) { 96 } else { 0 }
                }
                PatchKind::ExtrqImm {
                    dst,
                    field_len,
                    field_index,
                } => {
                    let key = SharedStubKey::ExtrqImm {
                        dst: *dst,
                        field_len: *field_len,
                        field_index: *field_index,
                    };
                    if shared_seen.insert(key) { 64 } else { 0 }
                }
                PatchKind::Monitorx | PatchKind::Mwaitx | PatchKind::Clwb => 0,
            };
            total_stub_bytes += est;
        }
        sections.push(SectionPlan {
            start,
            len,
            patches,
        });
    }

    if sections.is_empty() {
        return PatchReport::default();
    }

    // Allocate one near (±2 GiB) page/block if any stub is needed.
    let stub_alloc_len = if total_stub_bytes > 0 {
        total_stub_bytes.next_multiple_of(4096)
    } else {
        0
    };
    let stub_page = if stub_alloc_len > 0 {
        match crate::tls::near_block(base, info.size_of_image as usize, stub_alloc_len) {
            Ok(ptr) => Some(ptr),
            Err(err) => {
                tracing::warn!(%err, "console instructions: near stub block unavailable; leaving stubbed sites on VEH");
                None
            }
        }
    } else {
        None
    };

    let mut stub_cursor = 0usize;
    let mut shared_addrs: HashMap<SharedStubKey, usize> = HashMap::new();
    let mut report = PatchReport::default();
    // Per-section ready writes: `(offset, bytes)`.
    let mut section_writes: Vec<(usize, usize, Vec<(usize, Vec<u8>)>)> = Vec::new();

    for sec in &sections {
        let mut writes: Vec<(usize, Vec<u8>)> = Vec::with_capacity(sec.patches.len());
        for p in &sec.patches {
            let site_va = sec.start + p.offset;
            let return_va = site_va + p.len;
            match &p.kind {
                PatchKind::Monitorx => {
                    writes.push((p.offset, encode_nop(p.len)));
                    report.monitorx += 1;
                }
                PatchKind::Mwaitx => {
                    // `pause; nop` matches `std::hint::spin_loop()`.
                    writes.push((p.offset, vec![0xF3, 0x90, 0x90]));
                    report.mwaitx += 1;
                }
                PatchKind::Clwb => {
                    if let Some(Ok(disp)) = p.len.checked_sub(2).map(i8::try_from) {
                        writes.push((p.offset, vec![0xEB, disp as u8]));
                        report.clwb += 1;
                    }
                }
                PatchKind::ZeroLoopRax { limit } => {
                    let Some(page) = stub_page else { continue };
                    let stub_va = page as usize + stub_cursor;
                    let Ok(jmp_rel) = i32::try_from(stub_va as i64 - (site_va + 5) as i64) else {
                        continue;
                    };
                    let Some(stub) = emit_zero_loop_rax(*limit, stub_va, return_va, features.avx)
                    else {
                        continue;
                    };
                    if stub_cursor + stub.len() > stub_alloc_len {
                        continue;
                    }
                    // SAFETY: `page` is our fresh RW allocation of `stub_alloc_len` bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            stub.as_ptr(),
                            page.add(stub_cursor),
                            stub.len(),
                        );
                    }
                    stub_cursor = (stub_cursor + stub.len()).next_multiple_of(STUB_ALIGN);
                    writes.push((p.offset, encode_jmp_rel32_padded(jmp_rel, p.len)));
                    report.zero_loops += 1;
                }
                PatchKind::ZeroLoopPtr { ptr, limit } => {
                    let Some(page) = stub_page else { continue };
                    let stub_va = page as usize + stub_cursor;
                    let Ok(jmp_rel) = i32::try_from(stub_va as i64 - (site_va + 5) as i64) else {
                        continue;
                    };
                    let Some(stub) =
                        emit_zero_loop_ptr(*ptr, *limit, stub_va, return_va, features.avx)
                    else {
                        continue;
                    };
                    if stub_cursor + stub.len() > stub_alloc_len {
                        continue;
                    }
                    // SAFETY: `page` is our fresh RW allocation of `stub_alloc_len` bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            stub.as_ptr(),
                            page.add(stub_cursor),
                            stub.len(),
                        );
                    }
                    stub_cursor = (stub_cursor + stub.len()).next_multiple_of(STUB_ALIGN);
                    writes.push((p.offset, encode_jmp_rel32_padded(jmp_rel, p.len)));
                    report.zero_loops += 1;
                }
                PatchKind::ClzeroWithTail { tail } => {
                    let Some(page) = stub_page else { continue };
                    let stub_va = page as usize + stub_cursor;
                    let Ok(jmp_rel) = i32::try_from(stub_va as i64 - (site_va + 5) as i64) else {
                        continue;
                    };
                    let Some(stub) =
                        emit_clzero_with_tail(tail, stub_va, return_va, features.avx)
                    else {
                        continue;
                    };
                    if stub_cursor + stub.len() > stub_alloc_len {
                        continue;
                    }
                    // SAFETY: `page` is our fresh RW allocation of `stub_alloc_len` bytes.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            stub.as_ptr(),
                            page.add(stub_cursor),
                            stub.len(),
                        );
                    }
                    stub_cursor = (stub_cursor + stub.len()).next_multiple_of(STUB_ALIGN);
                    writes.push((p.offset, encode_jmp_rel32_padded(jmp_rel, p.len)));
                    report.clzero_single += 1;
                }
                PatchKind::InsertqImm {
                    dst,
                    src,
                    field_len,
                    field_index,
                } => {
                    let Some(page) = stub_page else { continue };
                    let key = SharedStubKey::InsertqImm {
                        dst: *dst,
                        src: *src,
                        field_len: *field_len,
                        field_index: *field_index,
                    };
                    let stub_va = if let Some(&addr) = shared_addrs.get(&key) {
                        addr
                    } else {
                        let stub = emit_insertq_imm(*dst, *src, *field_len, *field_index);
                        if stub_cursor + stub.len() > stub_alloc_len {
                            continue;
                        }
                        let addr = page as usize + stub_cursor;
                        // SAFETY: `page` is our fresh RW allocation of `stub_alloc_len` bytes.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                stub.as_ptr(),
                                page.add(stub_cursor),
                                stub.len(),
                            );
                        }
                        stub_cursor = (stub_cursor + stub.len()).next_multiple_of(STUB_ALIGN);
                        shared_addrs.insert(key, addr);
                        addr
                    };
                    let Ok(call_rel) = i32::try_from(stub_va as i64 - (site_va + 5) as i64) else {
                        continue;
                    };
                    writes.push((p.offset, encode_call_rel32_padded(call_rel, p.len)));
                    report.insertq += 1;
                }
                PatchKind::ExtrqImm {
                    dst,
                    field_len,
                    field_index,
                } => {
                    let Some(page) = stub_page else { continue };
                    let key = SharedStubKey::ExtrqImm {
                        dst: *dst,
                        field_len: *field_len,
                        field_index: *field_index,
                    };
                    let stub_va = if let Some(&addr) = shared_addrs.get(&key) {
                        addr
                    } else {
                        let stub = emit_extrq_imm(*dst, *field_len, *field_index);
                        if stub_cursor + stub.len() > stub_alloc_len {
                            continue;
                        }
                        let addr = page as usize + stub_cursor;
                        // SAFETY: `page` is our fresh RW allocation of `stub_alloc_len` bytes.
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                stub.as_ptr(),
                                page.add(stub_cursor),
                                stub.len(),
                            );
                        }
                        stub_cursor = (stub_cursor + stub.len()).next_multiple_of(STUB_ALIGN);
                        shared_addrs.insert(key, addr);
                        addr
                    };
                    let Ok(call_rel) = i32::try_from(stub_va as i64 - (site_va + 5) as i64) else {
                        continue;
                    };
                    writes.push((p.offset, encode_call_rel32_padded(call_rel, p.len)));
                    report.extrq += 1;
                }
            }
        }
        if !writes.is_empty() {
            section_writes.push((sec.start, sec.len, writes));
        }
    }

    if let Some(page) = stub_page
        && stub_cursor > 0
    {
        let mut old = 0u32;
        // SAFETY: `page` is our allocation of `stub_alloc_len` bytes; flipping RW -> RX before patching calls.
        let ok = unsafe { VirtualProtect(page.cast(), stub_alloc_len, PAGE_EXECUTE_READ, &mut old) != 0 };
        if !ok {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "console instructions: VirtualProtect(stubs, RX) failed; aborting load-time rewrite"
            );
            return PatchReport::default();
        }
        // SAFETY: flushing our newly populated executable stub block.
        unsafe { FlushInstructionCache(GetCurrentProcess(), page.cast(), stub_cursor) };
    }

    for (start, len, writes) in &section_writes {
        let mut old = 0u32;
        // SAFETY: executable section of the mapped image, no title thread running yet.
        if unsafe { VirtualProtect(*start as *const _, *len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            tracing::warn!(
                start = format_args!("{start:#x}"),
                error = %std::io::Error::last_os_error(),
                "console instructions: VirtualProtect(code, RWX) failed; leaving section on VEH"
            );
            continue;
        }
        // SAFETY: section is writable and exclusively owned before execution begins.
        unsafe {
            let code = std::slice::from_raw_parts_mut(*start as *mut u8, *len);
            for (offset, bytes) in writes {
                code[*offset..*offset + bytes.len()].copy_from_slice(bytes);
            }
            VirtualProtect(*start as *const _, *len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), *start as *const _, *len);
        }
    }

    if report.total() > 0 {
        tracing::info!(
            zero_loops = report.zero_loops,
            clzero = report.clzero_single,
            insertq = report.insertq,
            extrq = report.extrq,
            monitorx = report.monitorx,
            mwaitx = report.mwaitx,
            clwb = report.clwb,
            stub_bytes = stub_cursor,
            avx = features.avx,
            "console instructions: rewritten to native code at load time"
        );
    }
    report
}

/// Scans an executable section `code` (starting at `section_rva`) and returns
/// all verified, non-overlapping rewrites for instructions missing in `features`.
fn plan_section(
    code: &[u8],
    section_rva: u32,
    pdata: &[(u32, u32)],
    features: HostFeatures,
) -> Vec<PlannedPatch> {
    if !features.needs_any() || code.len() < 3 {
        return Vec::new();
    }

    let mut func_cache: HashMap<(u32, u32), FuncInfo> = HashMap::new();
    let mut planned: Vec<PlannedPatch> = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = code[cursor..].iter().position(|&b| b == 0x0F) {
        let i = cursor + rel;
        cursor = i + 1;
        if i + 1 >= code.len() {
            break;
        }
        match code[i + 1] {
            0x01 if i + 2 < code.len() => match code[i + 2] {
                0xFC if !features.clzero => {
                    if let Some(p) =
                        match_clzero_site(code, section_rva, i, pdata, &mut func_cache)
                    {
                        planned.push(p);
                    }
                }
                0xFA if !features.monitorx => {
                    let start = if i >= 1 && code[i - 1] == 0x67 { i - 1 } else { i };
                    let rva = section_rva + start as u32;
                    if let Some(ins) =
                        verified_pdata_insn(code, section_rva, rva, pdata, &mut func_cache)
                        && matches!(ins.code(), Code::Monitorxq | Code::Monitorxd)
                    {
                        planned.push(PlannedPatch {
                            offset: start,
                            len: ins.len(),
                            kind: PatchKind::Monitorx,
                        });
                    }
                }
                0xFB if !features.monitorx => {
                    let rva = section_rva + i as u32;
                    if let Some(ins) =
                        verified_pdata_insn(code, section_rva, rva, pdata, &mut func_cache)
                        && ins.code() == Code::Mwaitx
                        && ins.len() == 3
                    {
                        planned.push(PlannedPatch {
                            offset: i,
                            len: 3,
                            kind: PatchKind::Mwaitx,
                        });
                    }
                }
                _ => {}
            },
            0x78 if !features.sse4a => {
                if let Some(start) = sse_prefix_start(code, i, &[0x66, 0xF2]) {
                    let rva = section_rva + start as u32;
                    if let Some(ins) =
                        verified_pdata_insn(code, section_rva, rva, pdata, &mut func_cache)
                        && ins.len() >= 5
                    {
                        match ins.code() {
                            Code::Insertq_xmm_xmm_imm8_imm8 => {
                                if let (Some(dst), Some(src)) =
                                    (xmm_number(ins.op0_register()), xmm_number(ins.op1_register()))
                                {
                                    planned.push(PlannedPatch {
                                        offset: start,
                                        len: ins.len(),
                                        kind: PatchKind::InsertqImm {
                                            dst,
                                            src,
                                            field_len: ins.immediate8(),
                                            field_index: ins.immediate8_2nd(),
                                        },
                                    });
                                }
                            }
                            Code::Extrq_xmm_imm8_imm8 => {
                                if let Some(dst) = xmm_number(ins.op0_register()) {
                                    planned.push(PlannedPatch {
                                        offset: start,
                                        len: ins.len(),
                                        kind: PatchKind::ExtrqImm {
                                            dst,
                                            field_len: ins.immediate8(),
                                            field_index: ins.immediate8_2nd(),
                                        },
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            0xAE if !features.clwb => {
                if let Some(start) = sse_prefix_start(code, i, &[0x66]) {
                    let rva = section_rva + start as u32;
                    if let Some(ins) =
                        verified_pdata_insn(code, section_rva, rva, pdata, &mut func_cache)
                        && ins.code() == Code::Clwb_m8
                        && ins.op0_kind() == OpKind::Memory
                        && (4..=15).contains(&ins.len())
                    {
                        planned.push(PlannedPatch {
                            offset: start,
                            len: ins.len(),
                            kind: PatchKind::Clwb,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // Sort and discard any overlapping patches defensively.
    planned.sort_unstable_by_key(|p| p.offset);
    let mut out: Vec<PlannedPatch> = Vec::with_capacity(planned.len());
    let mut prev_end = 0usize;
    for p in planned {
        if p.offset >= prev_end {
            prev_end = p.offset + p.len;
            out.push(p);
        }
    }
    out
}

/// Finds the start offset of a `prefix [REX]? 0F ...` sequence where `0F` is at `of_pos`.
fn sse_prefix_start(code: &[u8], of_pos: usize, prefixes: &[u8]) -> Option<usize> {
    if of_pos >= 1 && prefixes.contains(&code[of_pos - 1]) {
        return Some(of_pos - 1);
    }
    if of_pos >= 2 && (0x40..=0x4F).contains(&code[of_pos - 1]) && prefixes.contains(&code[of_pos - 2]) {
        return Some(of_pos - 2);
    }
    None
}

/// Matches a `clzero` at `clzero_pos` against:
/// 1. Form 2 loop (`mov rax, ptr; add ptr, 0x40; clzero; cmp ptr, limit; jb start`)
/// 2. Form 1 loop (`clzero; add rax, 0x40; cmp rax, limit; jb start`)
/// 3. Standalone `clzero` + one safe RIP-independent instruction inside a `.pdata` function.
fn match_clzero_site(
    code: &[u8],
    section_rva: u32,
    clzero_pos: usize,
    pdata: &[(u32, u32)],
    func_cache: &mut HashMap<(u32, u32), FuncInfo>,
) -> Option<PlannedPatch> {
    // 1. Form 2: `mov rax, ptr; add ptr, 0x40; clzero; cmp ptr, limit; jb start`.
    for back in [7usize, 10usize] {
        if let Some(start) = clzero_pos.checked_sub(back)
            && let Some((len, ptr, limit)) = match_zero_loop_ptr(code, start, clzero_pos)
            && span_safe_in_pdata(code, section_rva, start, len, pdata, func_cache, false)
        {
            return Some(PlannedPatch {
                offset: start,
                len,
                kind: PatchKind::ZeroLoopPtr { ptr, limit },
            });
        }
    }

    // 2. Form 1: `clzero; add rax, 0x40; cmp rax, limit; jb start`.
    if let Some((len, limit)) = match_zero_loop_rax(code, clzero_pos)
        && span_safe_in_pdata(code, section_rva, clzero_pos, len, pdata, func_cache, false)
    {
        return Some(PlannedPatch {
            offset: clzero_pos,
            len,
            kind: PatchKind::ZeroLoopRax { limit },
        });
    }

    // 3. Standalone `clzero` + safe next instruction (strictly requires `.pdata` verification).
    let rva = section_rva + clzero_pos as u32;
    let func = get_func_info(code, section_rva, rva, pdata, func_cache)?;
    let ins = func.insns.get(&rva)?;
    if ins.code() != Code::Clzeroq || ins.len() != 3 {
        return None;
    }
    let next_rva = rva.checked_add(3)?;
    let next = func.insns.get(&next_rva)?;
    let total_len = 3 + next.len();
    if total_len < 5
        || next.len() > 15
        || next.flow_control() != FlowControl::Next
        || next.is_ip_rel_memory_operand()
        || is_console_only_code(next.code())
        || clzero_pos + total_len > code.len()
    {
        return None;
    }
    // No branch inside the function may target any interior byte (including `next_rva`).
    if ((rva + 1)..(rva + total_len as u32)).any(|t| func.branch_targets.contains(&t)) {
        return None;
    }
    Some(PlannedPatch {
        offset: clzero_pos,
        len: total_len,
        kind: PatchKind::ClzeroWithTail {
            tail: code[clzero_pos + 3..clzero_pos + total_len].to_vec(),
        },
    })
}

/// Decodes Form 1 (`clzero; add rax, 0x40; cmp rax, limit; jb start`) at `start`.
fn match_zero_loop_rax(code: &[u8], start: usize) -> Option<(usize, u8)> {
    let window = &code[start..code.len().min(start + 32)];
    let ip = start as u64;
    let mut decoder = Decoder::with_ip(64, window, ip, DecoderOptions::NONE);
    let mut next = || {
        let ins = decoder.decode();
        (!ins.is_invalid() && decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let clzero = next()?;
    if clzero.code() != Code::Clzeroq {
        return None;
    }
    let add = next()?;
    let adds_rax_64 = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds_rax_64 {
        return None;
    }
    let cmp = next()?;
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX
                && cmp.op1_register() != Register::RSP =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    }?;
    let jb = next()?;
    if !matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) || jb.near_branch_target() != ip {
        return None;
    }
    let len = (jb.next_ip() - ip) as usize;
    (len >= 5).then_some((len, limit))
}

/// Decodes Form 2 (`mov rax, ptr; add ptr, 0x40; clzero; cmp ptr, limit; jb start`)
/// starting at `start` with `clzero` at `clzero_pos`.
fn match_zero_loop_ptr(code: &[u8], start: usize, clzero_pos: usize) -> Option<(usize, u8, u8)> {
    let window = &code[start..code.len().min(start + 36)];
    let ip = start as u64;
    let mut decoder = Decoder::with_ip(64, window, ip, DecoderOptions::NONE);
    let mut next = || {
        let ins = decoder.decode();
        (!ins.is_invalid() && decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let mov = next()?;
    let ptr_reg = match mov.code() {
        Code::Mov_rm64_r64 | Code::Mov_r64_rm64
            if mov.op0_kind() == OpKind::Register
                && mov.op1_kind() == OpKind::Register
                && mov.op0_register() == Register::RAX
                && mov.op1_register() != Register::RAX
                && mov.op1_register() != Register::RSP =>
        {
            mov.op1_register()
        }
        _ => return None,
    };
    let ptr = gpr_number(ptr_reg)?;

    let add = next()?;
    let adds_ptr_64 = matches!(add.code(), Code::Add_rm64_imm8 | Code::Add_rm64_imm32)
        && add.op0_kind() == OpKind::Register
        && add.op0_register() == ptr_reg
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds_ptr_64 {
        return None;
    }

    let clzero = next()?;
    if clzero.code() != Code::Clzeroq || clzero.ip() != clzero_pos as u64 {
        return None;
    }

    let cmp = next()?;
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == ptr_reg
                && cmp.op1_register() != Register::RSP =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    }?;

    let jb = next()?;
    if !matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) || jb.near_branch_target() != ip {
        return None;
    }
    let len = (jb.next_ip() - ip) as usize;
    (len >= 5).then_some((len, ptr, limit))
}

/// Checks whether `[offset, offset + len)` is safe to overwrite when checked
/// against `.pdata`. If the address lies inside a `.pdata` function, verifies
/// that `offset` is a real decoded instruction boundary and that no branch in
/// the function targets an interior byte `(offset + 1)..(offset + len)`.
/// If `require_pdata` is false, leaf functions absent from `.pdata` are allowed.
fn span_safe_in_pdata(
    code: &[u8],
    section_rva: u32,
    offset: usize,
    len: usize,
    pdata: &[(u32, u32)],
    func_cache: &mut HashMap<(u32, u32), FuncInfo>,
    require_pdata: bool,
) -> bool {
    let rva = section_rva + offset as u32;
    let Some(func) = get_func_info(code, section_rva, rva, pdata, func_cache) else {
        return !require_pdata;
    };
    if !func.insns.contains_key(&rva) {
        return false;
    }
    !((rva + 1)..(rva + len as u32)).any(|t| func.branch_targets.contains(&t))
}

/// Returns the decoded instruction at `rva` if and only if `rva` lies inside a
/// `.pdata` function and decodes as an exact instruction boundary from its entry.
fn verified_pdata_insn(
    code: &[u8],
    section_rva: u32,
    rva: u32,
    pdata: &[(u32, u32)],
    func_cache: &mut HashMap<(u32, u32), FuncInfo>,
) -> Option<Instruction> {
    let func = get_func_info(code, section_rva, rva, pdata, func_cache)?;
    func.insns.get(&rva).copied()
}

/// Looks up and caches full `iced_x86` disassembly for the `.pdata` function
/// holding `rva`, if one exists within `code`.
fn get_func_info<'a>(
    code: &[u8],
    section_rva: u32,
    rva: u32,
    pdata: &[(u32, u32)],
    cache: &'a mut HashMap<(u32, u32), FuncInfo>,
) -> Option<&'a FuncInfo> {
    let idx = pdata.partition_point(|&(begin, _)| begin <= rva);
    let &(begin, end) = pdata.get(idx.checked_sub(1)?)?;
    if rva >= end || begin < section_rva {
        return None;
    }
    let rel_begin = (begin - section_rva) as usize;
    let rel_end = (end - section_rva) as usize;
    if rel_end > code.len() || rel_begin >= rel_end {
        return None;
    }
    Some(cache.entry((begin, end)).or_insert_with(|| {
        let mut insns = HashMap::new();
        let mut branch_targets = HashSet::new();
        let bytes = &code[rel_begin..rel_end];
        let mut decoder = Decoder::with_ip(64, bytes, u64::from(begin), DecoderOptions::NONE);
        while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
                break;
            }
            insns.insert(ins.ip() as u32, ins);
            if matches!(
                ins.flow_control(),
                FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch
            ) {
                let target = ins.near_branch_target();
                if target >= u64::from(begin) && target < u64::from(end) {
                    branch_targets.insert(target as u32);
                }
            }
        }
        FuncInfo {
            insns,
            branch_targets,
        }
    }))
}

fn is_console_only_code(code: Code) -> bool {
    matches!(
        code,
        Code::Clzeroq
            | Code::Clzerod
            | Code::Rdpru
            | Code::Rdpid_r64
            | Code::Monitorxq
            | Code::Monitorxd
            | Code::Mwaitx
            | Code::Clwb_m8
            | Code::Extrq_xmm_imm8_imm8
            | Code::Extrq_xmm_xmm
            | Code::Insertq_xmm_xmm_imm8_imm8
            | Code::Insertq_xmm_xmm
    )
}

fn gpr_number(reg: Register) -> Option<u8> {
    reg.is_gpr64().then(|| reg.number() as u8)
}

fn xmm_number(reg: Register) -> Option<u8> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number() as u8)
}

fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1u64 << n) - 1,
    }
}

// ---------------------------------------------------------------------------
// Native x86-64 machine-code emitters
// ---------------------------------------------------------------------------

/// `E9 rel32` followed by `0x90` NOP padding to `total_len`.
fn encode_jmp_rel32_padded(rel32: i32, total_len: usize) -> Vec<u8> {
    let mut out = vec![0x90; total_len];
    out[0] = 0xE9;
    out[1..5].copy_from_slice(&rel32.to_le_bytes());
    out
}

/// `E8 rel32` followed by `0x90` NOP padding to `total_len`.
fn encode_call_rel32_padded(rel32: i32, total_len: usize) -> Vec<u8> {
    let mut out = vec![0x90; total_len];
    out[0] = 0xE8;
    out[1..5].copy_from_slice(&rel32.to_le_bytes());
    out
}

/// Multi-byte canonical x86-64 NOP of length `len`.
fn encode_nop(len: usize) -> Vec<u8> {
    match len {
        0 => Vec::new(),
        1 => vec![0x90],
        2 => vec![0x66, 0x90],
        3 => vec![0x0F, 0x1F, 0x00],
        4 => vec![0x0F, 0x1F, 0x40, 0x00],
        _ => vec![0x90; len],
    }
}

/// `mov dst, src` (`REX.W 89 /r`, 64-bit GPRs `0..16`).
fn emit_mov_r64_r64(buf: &mut Vec<u8>, dst: u8, src: u8) {
    let rex = 0x48 | ((src >> 3) << 2) | (dst >> 3);
    let modrm = 0xC0 | ((src & 7) << 3) | (dst & 7);
    buf.extend_from_slice(&[rex, 0x89, modrm]);
}

/// `add reg, 0x40` (`REX.W 83 /0 40`, 64-bit GPR `0..16`).
fn emit_add_r64_64(buf: &mut Vec<u8>, reg: u8) {
    let rex = 0x48 | (reg >> 3);
    buf.extend_from_slice(&[rex, 0x83, 0xC0 | (reg & 7), 0x40]);
}

/// `and reg, -64` (`REX.W 83 /4 C0`, clears low 6 bits to 64-byte cache-line floor).
fn emit_and_r64_neg64(buf: &mut Vec<u8>, reg: u8) {
    let rex = 0x48 | (reg >> 3);
    buf.extend_from_slice(&[rex, 0x83, 0xE0 | (reg & 7), 0xC0]);
}

/// `cmp lhs, rhs` (`REX.W 39 /r`: computes `lhs - rhs`, 64-bit GPRs `0..16`).
fn emit_cmp_r64_r64(buf: &mut Vec<u8>, lhs: u8, rhs: u8) {
    let rex = 0x48 | ((rhs >> 3) << 2) | (lhs >> 3);
    let modrm = 0xC0 | ((rhs & 7) << 3) | (lhs & 7);
    buf.extend_from_slice(&[rex, 0x39, modrm]);
}

/// Saves `ymm0` (AVX) or `xmm0` (SSE2) on the stack and zeroes it.
fn emit_vec0_save_and_zero(buf: &mut Vec<u8>, avx: bool) {
    if avx {
        // sub rsp, 32
        buf.extend_from_slice(&[0x48, 0x83, 0xEC, 0x20]);
        // vmovups [rsp], ymm0
        buf.extend_from_slice(&[0xC5, 0xFC, 0x11, 0x04, 0x24]);
        // vxorps ymm0, ymm0, ymm0
        buf.extend_from_slice(&[0xC5, 0xFC, 0x57, 0xC0]);
    } else {
        // sub rsp, 16
        buf.extend_from_slice(&[0x48, 0x83, 0xEC, 0x10]);
        // movups [rsp], xmm0
        buf.extend_from_slice(&[0x0F, 0x11, 0x04, 0x24]);
        // xorps xmm0, xmm0
        buf.extend_from_slice(&[0x0F, 0x57, 0xC0]);
    }
}

/// Stores 64 zero bytes at `[scratch]` where `scratch` is 64-byte aligned and
/// in `{1(rcx), 2(rdx), 6(rsi), 7(rdi)}`.
fn emit_store_zero_line(buf: &mut Vec<u8>, scratch: u8, avx: bool) {
    debug_assert!(matches!(scratch, 1 | 2 | 6 | 7));
    if avx {
        // vmovaps [scratch], ymm0
        buf.extend_from_slice(&[0xC5, 0xFC, 0x29, scratch]);
        // vmovaps [scratch + 32], ymm0
        buf.extend_from_slice(&[0xC5, 0xFC, 0x29, 0x40 | scratch, 0x20]);
    } else {
        // movaps [scratch + {0, 16, 32, 48}], xmm0
        buf.extend_from_slice(&[0x0F, 0x29, scratch]);
        buf.extend_from_slice(&[0x0F, 0x29, 0x40 | scratch, 0x10]);
        buf.extend_from_slice(&[0x0F, 0x29, 0x40 | scratch, 0x20]);
        buf.extend_from_slice(&[0x0F, 0x29, 0x40 | scratch, 0x30]);
    }
}

/// Restores `ymm0`/`xmm0` and pops stack space using `lea` so RFLAGS are untouched.
fn emit_vec0_restore_keep_flags(buf: &mut Vec<u8>, avx: bool) {
    if avx {
        // vmovups ymm0, [rsp]
        buf.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x04, 0x24]);
        // lea rsp, [rsp + 32] (does not modify RFLAGS)
        buf.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0x20]);
    } else {
        // movups xmm0, [rsp]
        buf.extend_from_slice(&[0x0F, 0x10, 0x04, 0x24]);
        // lea rsp, [rsp + 16] (does not modify RFLAGS)
        buf.extend_from_slice(&[0x48, 0x8D, 0x64, 0x24, 0x10]);
    }
}

/// Legacy SSE `movq r64, xmm` (`66 REX.W 0F 7E /r`) where `r64` is `RAX(0)` or `RCX(1)` and
/// `xmm` is `0..16`.
fn emit_movq_r64_xmm(buf: &mut Vec<u8>, r64: u8, xmm: u8) {
    debug_assert!(r64 < 8 && xmm < 16);
    let modrm = 0xC0 | ((xmm & 7) << 3) | r64;
    let rex = 0x48 | ((xmm >> 3) << 2);
    buf.extend_from_slice(&[0x66, rex, 0x0F, 0x7E, modrm]);
}

/// Legacy SSE `movq xmm, r64` (`66 REX.W 0F 6E /r`) where `r64` is `RAX(0)` or `RCX(1)` and
/// `xmm` is `0..16`.
///
/// Always uses the legacy SSE encoding (never VEX `vmovq`) so bits 127:64 are cleared while
/// bits 255:128 of the destination YMM register remain untouched — matching both hardware
/// SSE4a `insertq`/`extrq` and the VEH fallback in `console_insn::emulate`.
fn emit_movq_xmm_r64(buf: &mut Vec<u8>, xmm: u8, r64: u8) {
    debug_assert!(r64 < 8 && xmm < 16);
    let modrm = 0xC0 | ((xmm & 7) << 3) | r64;
    let rex = 0x48 | ((xmm >> 3) << 2);
    buf.extend_from_slice(&[0x66, rex, 0x0F, 0x6E, modrm]);
}

/// Appends `jmp return_va` (`E9 rel32`) relative to `stub_va + buf.len()`.
fn emit_jmp_back(buf: &mut Vec<u8>, stub_va: usize, return_va: usize) -> Option<()> {
    let next_va = stub_va.checked_add(buf.len())?.checked_add(5)?;
    let rel = i32::try_from(return_va as i64 - next_va as i64).ok()?;
    buf.push(0xE9);
    buf.extend_from_slice(&rel.to_le_bytes());
    Some(())
}

/// Emits a native stub for Form 1 (`clzero; add rax, 0x40; cmp rax, limit; jb`).
/// Preserves all GPRs (except `rax`), `ymm0`/`xmm0`, and returns with exact
/// final `rax` and `cmp rax, limit` RFLAGS.
fn emit_zero_loop_rax(limit: u8, stub_va: usize, return_va: usize, avx: bool) -> Option<Vec<u8>> {
    if limit == 0 || limit == 4 || limit >= 16 {
        return None;
    }
    let scratch = if limit != 1 { 1u8 } else { 2u8 }; // RCX or RDX
    let mut buf = Vec::with_capacity(64);
    buf.push(0x50 + scratch); // push scratch
    emit_vec0_save_and_zero(&mut buf, avx);
    let loop_start = buf.len();
    emit_mov_r64_r64(&mut buf, scratch, 0); // mov scratch, rax
    emit_and_r64_neg64(&mut buf, scratch); // and scratch, -64
    emit_store_zero_line(&mut buf, scratch, avx);
    emit_add_r64_64(&mut buf, 0); // add rax, 0x40
    emit_cmp_r64_r64(&mut buf, 0, limit); // cmp rax, limit
    let rel = i8::try_from(loop_start as isize - (buf.len() + 2) as isize).ok()?;
    buf.extend_from_slice(&[0x72, rel as u8]); // jb loop_start
    emit_vec0_restore_keep_flags(&mut buf, avx);
    buf.push(0x58 + scratch); // pop scratch
    emit_jmp_back(&mut buf, stub_va, return_va)?;
    Some(buf)
}

/// Emits a native stub for Form 2 (`mov rax, ptr; add ptr, 0x40; clzero; cmp ptr, limit; jb`).
/// Preserves all GPRs (except `rax` and `ptr`), `ymm0`/`xmm0`, and returns with
/// exact final `rax`, `ptr`, and `cmp ptr, limit` RFLAGS.
fn emit_zero_loop_ptr(
    ptr: u8,
    limit: u8,
    stub_va: usize,
    return_va: usize,
    avx: bool,
) -> Option<Vec<u8>> {
    if ptr == 0 || ptr == 4 || ptr >= 16 || limit == 4 || limit >= 16 {
        return None;
    }
    let scratch = [1u8, 2, 6, 7]
        .into_iter()
        .find(|&r| r != ptr && r != limit)?;
    let mut buf = Vec::with_capacity(72);
    buf.push(0x50 + scratch); // push scratch
    emit_vec0_save_and_zero(&mut buf, avx);
    let loop_start = buf.len();
    emit_mov_r64_r64(&mut buf, 0, ptr); // mov rax, ptr
    emit_add_r64_64(&mut buf, ptr); // add ptr, 0x40
    emit_mov_r64_r64(&mut buf, scratch, 0); // mov scratch, rax
    emit_and_r64_neg64(&mut buf, scratch); // and scratch, -64
    emit_store_zero_line(&mut buf, scratch, avx);
    emit_cmp_r64_r64(&mut buf, ptr, limit); // cmp ptr, limit
    let rel = i8::try_from(loop_start as isize - (buf.len() + 2) as isize).ok()?;
    buf.extend_from_slice(&[0x72, rel as u8]); // jb loop_start
    emit_vec0_restore_keep_flags(&mut buf, avx);
    buf.push(0x58 + scratch); // pop scratch
    emit_jmp_back(&mut buf, stub_va, return_va)?;
    Some(buf)
}

/// Emits a native stub for a standalone `clzero` followed by one relocated
/// RIP-independent instruction `tail`. Preserves all registers and RFLAGS
/// before executing `tail`.
fn emit_clzero_with_tail(
    tail: &[u8],
    stub_va: usize,
    return_va: usize,
    avx: bool,
) -> Option<Vec<u8>> {
    let scratch = 1u8; // RCX
    let mut buf = Vec::with_capacity(64 + tail.len());
    buf.push(0x9C); // pushfq
    buf.push(0x50 + scratch); // push rcx
    emit_vec0_save_and_zero(&mut buf, avx);
    emit_mov_r64_r64(&mut buf, scratch, 0); // mov rcx, rax
    emit_and_r64_neg64(&mut buf, scratch); // and rcx, -64
    emit_store_zero_line(&mut buf, scratch, avx);
    emit_vec0_restore_keep_flags(&mut buf, avx);
    buf.push(0x58 + scratch); // pop rcx
    buf.push(0x9D); // popfq (exact original state restored before `tail`)
    buf.extend_from_slice(tail);
    emit_jmp_back(&mut buf, stub_va, return_va)?;
    Some(buf)
}

/// Emits a `call`-invoked native stub for `insertq xmm_dst, xmm_src, len, index`.
/// Preserves all GPRs, RFLAGS, and `ymm_dst[255:128]`; writes `dst.Low` and clears `dst.High`.
fn emit_insertq_imm(dst: u8, src: u8, field_len: u8, field_index: u8) -> Vec<u8> {
    let mask = field_mask(field_len);
    let at = field_index & 63;
    let keep_mask = !(mask.wrapping_shl(u32::from(at)));

    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&[0x9C, 0x50, 0x51, 0x52]); // pushfq; push rax; push rcx; push rdx
    emit_movq_r64_xmm(&mut buf, 0, dst); // movq rax, xmm_dst
    emit_movq_r64_xmm(&mut buf, 1, src); // movq rcx, xmm_src

    if keep_mask == 0 {
        buf.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
    } else if keep_mask != u64::MAX {
        buf.extend_from_slice(&[0x48, 0xBA]); // movabs rdx, keep_mask
        buf.extend_from_slice(&keep_mask.to_le_bytes());
        buf.extend_from_slice(&[0x48, 0x21, 0xD0]); // and rax, rdx
    }

    if mask != u64::MAX {
        buf.extend_from_slice(&[0x48, 0xBA]); // movabs rdx, mask
        buf.extend_from_slice(&mask.to_le_bytes());
        buf.extend_from_slice(&[0x48, 0x21, 0xD1]); // and rcx, rdx
    }
    if at != 0 {
        buf.extend_from_slice(&[0x48, 0xC1, 0xE1, at]); // shl rcx, at
    }
    buf.extend_from_slice(&[0x48, 0x09, 0xC8]); // or rax, rcx
    emit_movq_xmm_r64(&mut buf, dst, 0); // movq xmm_dst, rax (legacy SSE: keeps ymm_dst[255:128])
    buf.extend_from_slice(&[0x5A, 0x59, 0x58, 0x9D, 0xC3]); // pop rdx; pop rcx; pop rax; popfq; ret
    buf
}

/// Emits a `call`-invoked native stub for `extrq xmm_dst, len, index`.
/// Preserves all GPRs, RFLAGS, and `ymm_dst[255:128]`; writes `dst.Low` and clears `dst.High`.
fn emit_extrq_imm(dst: u8, field_len: u8, field_index: u8) -> Vec<u8> {
    let mask = field_mask(field_len);
    let at = field_index & 63;

    let mut buf = Vec::with_capacity(48);
    buf.extend_from_slice(&[0x9C, 0x50, 0x52]); // pushfq; push rax; push rdx
    emit_movq_r64_xmm(&mut buf, 0, dst); // movq rax, xmm_dst
    if at != 0 {
        buf.extend_from_slice(&[0x48, 0xC1, 0xE8, at]); // shr rax, at
    }
    if mask != u64::MAX {
        buf.extend_from_slice(&[0x48, 0xBA]); // movabs rdx, mask
        buf.extend_from_slice(&mask.to_le_bytes());
        buf.extend_from_slice(&[0x48, 0x21, 0xD0]); // and rax, rdx
    }
    emit_movq_xmm_r64(&mut buf, dst, 0); // movq xmm_dst, rax (legacy SSE: keeps ymm_dst[255:128])
    buf.extend_from_slice(&[0x5A, 0x58, 0x9D, 0xC3]); // pop rdx; pop rax; popfq; ret
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_missing(avx: bool) -> HostFeatures {
        HostFeatures {
            clzero: false,
            sse4a: false,
            monitorx: false,
            clwb: false,
            avx,
        }
    }

    fn decode_all_valid(bytes: &[u8], base_ip: u64) -> Vec<Instruction> {
        let mut decoder = Decoder::with_ip(64, bytes, base_ip, DecoderOptions::NONE);
        let mut out = Vec::new();
        while decoder.can_decode() {
            let ins = decoder.decode();
            assert!(!ins.is_invalid(), "invalid instruction in stub at {:#x}: {:02x?}", ins.ip(), bytes);
            assert_eq!(decoder.last_error(), DecoderError::None);
            out.push(ins);
        }
        assert_eq!(decoder.position(), bytes.len());
        out
    }

    #[test]
    fn parse_enabled_handles_unset_on_and_trimmed_off_values() {
        use std::ffi::OsStr;
        assert!(parse_enabled(None));
        for v in ["", "1", "on", "ON", "true", "yes", " 1 "] {
            assert!(parse_enabled(Some(OsStr::new(v))), "{v:?} should be enabled");
        }
        for v in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "\toff\r\n"] {
            assert!(!parse_enabled(Some(OsStr::new(v))), "{v:?} should be disabled");
        }
    }

    #[test]
    fn host_with_all_features_plans_nothing() {
        let features = HostFeatures {
            clzero: true,
            sse4a: true,
            monitorx: true,
            clwb: true,
            avx: true,
        };
        assert!(!features.needs_any());
        // clzero; add rax, 0x40; cmp rax, r10; jb -12
        let code = [0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x4C, 0x39, 0xD0, 0x72, 0xF4];
        assert!(plan_section(&code, 0x1000, &[], features).is_empty());
    }

    #[test]
    fn plans_both_zero_loop_forms_even_in_leaf_functions() {
        // Form 1: clzero; add rax, 0x40; cmp rax, r10; jb -12
        let mut code = vec![
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC0, 0x40, 0x4C, 0x39, 0xD0, 0x72, 0xF4,
        ];
        // Padding
        code.extend_from_slice(&[0x90, 0x90, 0x90, 0x90]);
        // Form 2: mov rax, r10; add r10, 0x40; clzero; cmp r10, r11; jb -15
        let form2_off = code.len();
        code.extend_from_slice(&[
            0x4C, 0x89, 0xD0, 0x49, 0x83, 0xC2, 0x40, 0x0F, 0x01, 0xFC, 0x4D, 0x39, 0xDA, 0x72,
            0xF1,
        ]);

        let patches = plan_section(&code, 0x1000, &[], all_missing(true));
        assert_eq!(patches.len(), 2);
        assert_eq!(
            patches[0],
            PlannedPatch {
                offset: 0,
                len: 12,
                kind: PatchKind::ZeroLoopRax { limit: 10 },
            }
        );
        assert_eq!(
            patches[1],
            PlannedPatch {
                offset: form2_off,
                len: 15,
                kind: PatchKind::ZeroLoopPtr { ptr: 10, limit: 11 },
            }
        );
    }

    #[test]
    fn plans_pdata_verified_single_clzero_insertq_extrq_monitorx_mwaitx_clwb() {
        let mut code = Vec::new();
        // 0: clzero; add rdi, 0x50
        let clzero_off = code.len();
        code.extend_from_slice(&[0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC7, 0x50]);
        // 7: insertq xmm1, xmm2, 8, 16 (F2 0F 78 CA 08 10)
        let insq_plain = code.len();
        code.extend_from_slice(&[0xF2, 0x0F, 0x78, 0xCA, 0x08, 0x10]);
        // 13: insertq xmm9, xmm10, 12, 4 (F2 45 0F 78 CA 0C 04)
        let insq_rex = code.len();
        code.extend_from_slice(&[0xF2, 0x45, 0x0F, 0x78, 0xCA, 0x0C, 0x04]);
        // 20: extrq xmm3, 10, 6 (66 0F 78 C3 0A 06)
        let extrq_off = code.len();
        code.extend_from_slice(&[0x66, 0x0F, 0x78, 0xC3, 0x0A, 0x06]);
        // 26: monitorx; mwaitx; clwb [rcx]
        let mon_off = code.len();
        code.extend_from_slice(&[0x0F, 0x01, 0xFA]);
        let mw_off = code.len();
        code.extend_from_slice(&[0x0F, 0x01, 0xFB]);
        let clwb_off = code.len();
        code.extend_from_slice(&[0x66, 0x0F, 0xAE, 0x31]);
        code.push(0xC3); // ret

        let pdata = [(0x1000u32, 0x1000u32 + code.len() as u32)];
        let patches = plan_section(&code, 0x1000, &pdata, all_missing(true));
        assert_eq!(patches.len(), 7);
        assert_eq!(
            patches[0],
            PlannedPatch {
                offset: clzero_off,
                len: 7,
                kind: PatchKind::ClzeroWithTail {
                    tail: vec![0x48, 0x83, 0xC7, 0x50],
                },
            }
        );
        assert_eq!(
            patches[1],
            PlannedPatch {
                offset: insq_plain,
                len: 6,
                kind: PatchKind::InsertqImm {
                    dst: 1,
                    src: 2,
                    field_len: 8,
                    field_index: 16,
                },
            }
        );
        assert_eq!(
            patches[2],
            PlannedPatch {
                offset: insq_rex,
                len: 7,
                kind: PatchKind::InsertqImm {
                    dst: 9,
                    src: 10,
                    field_len: 12,
                    field_index: 4,
                },
            }
        );
        assert_eq!(
            patches[3],
            PlannedPatch {
                offset: extrq_off,
                len: 6,
                kind: PatchKind::ExtrqImm {
                    dst: 3,
                    field_len: 10,
                    field_index: 6,
                },
            }
        );
        assert_eq!(
            patches[4],
            PlannedPatch {
                offset: mon_off,
                len: 3,
                kind: PatchKind::Monitorx,
            }
        );
        assert_eq!(
            patches[5],
            PlannedPatch {
                offset: mw_off,
                len: 3,
                kind: PatchKind::Mwaitx,
            }
        );
        assert_eq!(
            patches[6],
            PlannedPatch {
                offset: clwb_off,
                len: 4,
                kind: PatchKind::Clwb,
            }
        );
    }

    #[test]
    fn refuses_standalone_clzero_when_branch_targets_tail_or_outside_pdata() {
        // Branch jumping directly to `add rdi, 0x50` (offset 5):
        // 0: je +3 (-> offset 5)
        // 2: clzero (3 bytes)
        // 5: add rdi, 0x50 (4 bytes)
        // 9: ret
        let code = [0x74, 0x03, 0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC7, 0x50, 0xC3];
        let pdata = [(0x1000u32, 0x1000u32 + code.len() as u32)];
        assert!(plan_section(&code, 0x1000, &pdata, all_missing(true)).is_empty());

        // Outside `.pdata`, standalone `clzero` and `insertq` must not be patched.
        let non_pdata = [
            0x0F, 0x01, 0xFC, 0x48, 0x83, 0xC7, 0x50, 0xF2, 0x0F, 0x78, 0xCA, 0x08, 0x10,
        ];
        assert!(plan_section(&non_pdata, 0x1000, &[], all_missing(true)).is_empty());
    }

    #[test]
    fn ignores_bytes_inside_immediate_operands() {
        // `movabs rax, 0x001008ca780ff290` embeds `F2 0F 78 CA 08 10` inside a mov immediate!
        let code = [
            0x48, 0xB8, 0x90, 0xF2, 0x0F, 0x78, 0xCA, 0x08, 0x10, 0x00, 0xC3,
        ];
        let pdata = [(0x1000u32, 0x1000u32 + code.len() as u32)];
        assert!(plan_section(&code, 0x1000, &pdata, all_missing(true)).is_empty());
    }

    #[test]
    fn emitted_stubs_decode_cleanly_for_all_registers_avx_and_sse2() {
        for avx in [false, true] {
            for limit in (1..16u8).filter(|&r| r != 4) {
                let stub = emit_zero_loop_rax(limit, 0x10_0000, 0x10_1000, avx).unwrap();
                decode_all_valid(&stub, 0x10_0000);
            }
            for ptr in (1..16u8).filter(|&r| r != 4) {
                for limit in [0u8, 1, 2, 6, 7, 10, 11, 15] {
                    let stub = emit_zero_loop_ptr(ptr, limit, 0x10_0000, 0x10_1000, avx).unwrap();
                    decode_all_valid(&stub, 0x10_0000);
                }
            }
            let tail_stub =
                emit_clzero_with_tail(&[0x48, 0x83, 0xC7, 0x50], 0x10_0000, 0x10_1000, avx).unwrap();
            decode_all_valid(&tail_stub, 0x10_0000);

            for dst in 0..16u8 {
                for src in [0u8, dst, (dst + 7) & 15, 15] {
                    for (len, idx) in [(0, 0), (1, 0), (8, 16), (32, 32), (63, 1), (16, 56)] {
                        let stub = emit_insertq_imm(dst, src, len, idx);
                        let insns = decode_all_valid(&stub, 0x10_0000);
                        assert!(
                            insns.iter().all(|i| i.encoding() == iced_x86::EncodingKind::Legacy),
                            "insertq stub must use legacy SSE MOVQ (not VEX) to preserve YMM[255:128]"
                        );
                    }
                }
                for (len, idx) in [(0, 0), (1, 63), (8, 16), (40, 30)] {
                    let stub = emit_extrq_imm(dst, len, idx);
                    let insns = decode_all_valid(&stub, 0x10_0000);
                    assert!(
                        insns.iter().all(|i| i.encoding() == iced_x86::EncodingKind::Legacy),
                        "extrq stub must use legacy SSE MOVQ (not VEX) to preserve YMM[255:128]"
                    );
                }
            }
        }
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    mod exec_tests {
        use super::*;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };

        struct ExecBuf {
            ptr: *mut u8,
        }

        impl ExecBuf {
            fn new(size: usize) -> Self {
                // SAFETY: allocates a private RWX test page freed on Drop.
                let ptr = unsafe {
                    VirtualAlloc(
                        std::ptr::null(),
                        size,
                        MEM_COMMIT | MEM_RESERVE,
                        PAGE_EXECUTE_READWRITE,
                    )
                };
                assert!(!ptr.is_null());
                Self { ptr: ptr.cast() }
            }
        }

        impl Drop for ExecBuf {
            fn drop(&mut self) {
                // SAFETY: matches VirtualAlloc above.
                unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
            }
        }

        fn ref_insertq(dst: u64, src: u64, len: u8, idx: u8) -> u64 {
            let mask = field_mask(len);
            let at = idx & 63;
            (dst & !mask.wrapping_shl(u32::from(at))) | ((src & mask).wrapping_shl(u32::from(at)))
        }

        fn ref_extrq(dst: u64, len: u8, idx: u8) -> u64 {
            (dst >> (idx & 63)) & field_mask(len)
        }

        /// Executes real generated `ZeroLoopRax` and `ZeroLoopPtr` stubs on the host CPU
        /// and verifies exact memory zeroing, final `rax`/`ptr`, and `ymm0`/`xmm0` preservation.
        #[test]
        fn executes_zero_loop_stubs_bit_exact() {
            let modes: Vec<bool> = if std::is_x86_feature_detected!("avx") {
                vec![false, true]
            } else {
                vec![false]
            };
            for avx in modes {
                // 64-byte aligned 512-byte buffer + 64-byte guard lines before & after.
                #[repr(C, align(64))]
                struct Aligned([u8; 640]);
                let mut buf = Aligned([0xA5; 640]);

                // Test Form 1: wrapper sets rax = rcx (start), r10 = rdx (limit),
                // saves/restores r10, jumps into stub, returns final rax.
                let mem = ExecBuf::new(4096);
                let stub_off = 256usize;
                let stub_va = mem.ptr as usize + stub_off;

                let mut wrapper = Vec::new();
                // mov r10, rdx; mov rax, rcx
                wrapper.extend_from_slice(&[0x49, 0x89, 0xD2, 0x48, 0x89, 0xC8]);
                let jmp_pos = wrapper.len();
                let rel = (stub_va as i64 - (mem.ptr as usize + jmp_pos + 5) as i64) as i32;
                wrapper.push(0xE9);
                wrapper.extend_from_slice(&rel.to_le_bytes());
                let ret_va = mem.ptr as usize + wrapper.len();
                wrapper.push(0xC3); // ret (returns rax)

                let stub = emit_zero_loop_rax(10, stub_va, ret_va, avx).unwrap();
                unsafe {
                    std::ptr::copy_nonoverlapping(wrapper.as_ptr(), mem.ptr, wrapper.len());
                    std::ptr::copy_nonoverlapping(
                        stub.as_ptr(),
                        mem.ptr.add(stub_off),
                        stub.len(),
                    );
                }
                let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(mem.ptr) };

                // Unaligned start (+19 bytes into line 1), spanning 4 cache lines (lines 1..5).
                let base_ptr = buf.0.as_mut_ptr() as u64;
                let start = base_ptr + 64 + 19;
                let limit = base_ptr + 64 * 5;
                let final_rax = f(start, limit);
                assert_eq!(final_rax, start + 64 * 4);
                assert!(buf.0[0..64].iter().all(|&b| b == 0xA5));
                assert!(buf.0[64..320].iter().all(|&b| b == 0));
                assert!(buf.0[320..640].iter().all(|&b| b == 0xA5));

                // Test Form 2: wrapper sets r10 = rcx (ptr), r11 = rdx (limit),
                // jumps to stub, returns final r10 in rax (checks both rax and r10).
                buf.0.fill(0x5A);
                let mut w2 = Vec::new();
                // mov r10, rcx; mov r11, rdx
                w2.extend_from_slice(&[0x49, 0x89, 0xCA, 0x49, 0x89, 0xD3]);
                let jmp2_pos = w2.len();
                let rel2 = (stub_va as i64 - (mem.ptr as usize + jmp2_pos + 5) as i64) as i32;
                w2.push(0xE9);
                w2.extend_from_slice(&rel2.to_le_bytes());
                let ret2_va = mem.ptr as usize + w2.len();
                // Store final rax to [r8] and return r10 in rax:
                // mov [r8], rax; mov rax, r10; ret
                w2.extend_from_slice(&[0x49, 0x89, 0x00, 0x4C, 0x89, 0xD0, 0xC3]);

                let stub2 = emit_zero_loop_ptr(10, 11, stub_va, ret2_va, avx).unwrap();
                unsafe {
                    std::ptr::copy_nonoverlapping(w2.as_ptr(), mem.ptr, w2.len());
                    std::ptr::copy_nonoverlapping(
                        stub2.as_ptr(),
                        mem.ptr.add(stub_off),
                        stub2.len(),
                    );
                }
                let f2: extern "C" fn(u64, u64, *mut u64) -> u64 =
                    unsafe { std::mem::transmute(mem.ptr) };
                let mut out_rax = 0u64;
                let start2 = base_ptr + 128 + 7;
                let limit2 = base_ptr + 128 + 64 * 3;
                let final_ptr = f2(start2, limit2, &mut out_rax);
                assert_eq!(final_ptr, start2 + 64 * 3);
                assert_eq!(out_rax, start2 + 64 * 2);
                assert!(buf.0[0..128].iter().all(|&b| b == 0x5A));
                assert!(buf.0[128..320].iter().all(|&b| b == 0));
                assert!(buf.0[320..640].iter().all(|&b| b == 0x5A));
            }
        }

        /// Executes real generated `ClzeroWithTail` stubs (`clzero; add r8, 0x50`)
        /// on the host CPU and verifies 64-byte cache-line zeroing plus exact tail execution.
        #[test]
        fn executes_clzero_with_tail_stub_bit_exact() {
            let modes: Vec<bool> = if std::is_x86_feature_detected!("avx") {
                vec![false, true]
            } else {
                vec![false]
            };
            let mem = ExecBuf::new(4096);
            let stub_off = 256usize;
            let stub_va = mem.ptr as usize + stub_off;

            for avx in modes {
                #[repr(C, align(64))]
                struct Aligned([u8; 192]);
                let mut buf = Aligned([0xCC; 192]);

                // Wrapper: fn(addr_in_rcx: u64, val_in_rdx: u64) -> u64
                // Sets rax = rcx, r8 = rdx, jumps to stub (`clzero; add r8, 0x50`),
                // returns updated r8 in rax.
                let mut w = Vec::new();
                // mov rax, rcx; mov r8, rdx
                w.extend_from_slice(&[0x48, 0x89, 0xC8, 0x49, 0x89, 0xD0]);
                let jmp_pos = w.len();
                let rel = (stub_va as i64 - (mem.ptr as usize + jmp_pos + 5) as i64) as i32;
                w.push(0xE9);
                w.extend_from_slice(&rel.to_le_bytes());
                let ret_va = mem.ptr as usize + w.len();
                // mov rax, r8; ret
                w.extend_from_slice(&[0x4C, 0x89, 0xC0, 0xC3]);

                // Tail instruction: `add r8, 0x50` (`49 83 C0 50`)
                let stub = emit_clzero_with_tail(&[0x49, 0x83, 0xC0, 0x50], stub_va, ret_va, avx)
                    .unwrap();
                unsafe {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), mem.ptr, w.len());
                    std::ptr::copy_nonoverlapping(
                        stub.as_ptr(),
                        mem.ptr.add(stub_off),
                        stub.len(),
                    );
                }
                let f: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(mem.ptr) };
                let target = buf.0.as_mut_ptr() as u64 + 64 + 23; // unaligned inside middle line
                let out_r8 = f(target, 0x1000);
                assert_eq!(out_r8, 0x1050);
                assert!(buf.0[0..64].iter().all(|&b| b == 0xCC));
                assert!(buf.0[64..128].iter().all(|&b| b == 0));
                assert!(buf.0[128..192].iter().all(|&b| b == 0xCC));
            }
        }

        /// Executes real generated `insertq` and `extrq` stubs on the host CPU
        /// and verifies exact 128-bit XMM output, GPR/RFLAGS preservation, and
        /// (on AVX hosts) exact preservation of destination `ymm_dst[255:128]`.
        #[test]
        fn executes_insertq_and_extrq_stubs_bit_exact() {
            let mem = ExecBuf::new(4096);
            let stub_off = 256usize;
            let stub_va = mem.ptr as usize + stub_off;

            let emit_movups_store_rsp = |b: &mut Vec<u8>, xmm: u8, disp: u8| {
                if xmm >= 8 {
                    b.push(0x44);
                }
                b.extend_from_slice(&[0x0F, 0x11, 0x44 | ((xmm & 7) << 3), 0x24, disp]);
            };
            let emit_movups_load_rsp = |b: &mut Vec<u8>, xmm: u8, disp: u8| {
                if xmm >= 8 {
                    b.push(0x44);
                }
                b.extend_from_slice(&[0x0F, 0x10, 0x44 | ((xmm & 7) << 3), 0x24, disp]);
            };
            let emit_movups_load_gpr = |b: &mut Vec<u8>, xmm: u8, gpr: u8| {
                if xmm >= 8 {
                    b.push(0x44);
                }
                b.extend_from_slice(&[0x0F, 0x10, ((xmm & 7) << 3) | gpr]);
            };
            let emit_movups_store_gpr = |b: &mut Vec<u8>, gpr: u8, xmm: u8| {
                if xmm >= 8 {
                    b.push(0x44);
                }
                b.extend_from_slice(&[0x0F, 0x11, ((xmm & 7) << 3) | gpr]);
            };

            let cases = [
                (1u8, 2u8, 8u8, 16u8),
                (9u8, 10u8, 0u8, 0u8),
                (3u8, 3u8, 12u8, 20u8),
                (15u8, 0u8, 16u8, 56u8),
                (0u8, 15u8, 63u8, 1u8),
            ];

            for &(dst_reg, src_reg, len, idx) in &cases {
                // Wrapper: fn(dst_ptr: *mut [u64; 2], src_ptr: *const [u64; 2], out_state: *mut [u64; 4])
                // Seeds rax/rcx/rdx and RFLAGS (CF=1, SF=0, ZF=0, OF=0 via `stc`), calls stub,
                // records post-call (rax, rcx, rdx, rflags_masked) into [r8], and stores xmm_dst -> [dst_ptr].
                let mut w = Vec::new();
                w.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 40
                emit_movups_store_rsp(&mut w, dst_reg, 0);
                emit_movups_store_rsp(&mut w, src_reg, 16);
                emit_movups_load_gpr(&mut w, src_reg, 2); // movups xmm_src, [rdx]
                emit_movups_load_gpr(&mut w, dst_reg, 1); // movups xmm_dst, [rcx]
                // mov r9, rcx (preserve dst_ptr while testing rcx preservation)
                w.extend_from_slice(&[0x49, 0x89, 0xC9]);
                // movabs rax, 0x1111_2222_3333_4444
                w.extend_from_slice(&[0x48, 0xB8]);
                w.extend_from_slice(&0x1111_2222_3333_4444u64.to_le_bytes());
                // movabs rcx, 0x5555_6666_7777_8888
                w.extend_from_slice(&[0x48, 0xB9]);
                w.extend_from_slice(&0x5555_6666_7777_8888u64.to_le_bytes());
                // movabs rdx, 0x9999_AAAA_BBBB_CCCC
                w.extend_from_slice(&[0x48, 0xBA]);
                w.extend_from_slice(&0x9999_AAAA_BBBB_CCCCu64.to_le_bytes());
                // stc (sets CF=1)
                w.push(0xF9);
                let call_pos = w.len();
                let rel = (stub_va as i64 - (mem.ptr as usize + call_pos + 5) as i64) as i32;
                w.push(0xE8);
                w.extend_from_slice(&rel.to_le_bytes());
                // pushfq; mov [r8], rax; mov [r8+8], rcx; mov [r8+16], rdx; pop rax; mov [r8+24], rax
                w.extend_from_slice(&[
                    0x9C,
                    0x49, 0x89, 0x00,
                    0x49, 0x89, 0x48, 0x08,
                    0x49, 0x89, 0x50, 0x10,
                    0x58,
                    0x49, 0x89, 0x40, 0x18,
                ]);
                // mov rcx, r9; movups [rcx], xmm_dst
                w.extend_from_slice(&[0x4C, 0x89, 0xC9]);
                emit_movups_store_gpr(&mut w, 1, dst_reg);
                emit_movups_load_rsp(&mut w, src_reg, 16);
                emit_movups_load_rsp(&mut w, dst_reg, 0);
                w.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]); // add rsp, 40; ret
                decode_all_valid(&w, mem.ptr as u64);

                let stub = emit_insertq_imm(dst_reg, src_reg, len, idx);
                unsafe {
                    std::ptr::copy_nonoverlapping(w.as_ptr(), mem.ptr, w.len());
                    std::ptr::copy_nonoverlapping(
                        stub.as_ptr(),
                        mem.ptr.add(stub_off),
                        stub.len(),
                    );
                }
                let f: extern "C" fn(*mut [u64; 2], *const [u64; 2], *mut [u64; 4]) =
                    unsafe { std::mem::transmute(mem.ptr) };

                let mut dst_val = [0xDEAD_BEEF_CAFE_BABEu64, 0x1122_3344_5566_7788u64];
                let src_val = [0x0123_4567_89AB_CDEFu64, 0xFEDC_BA98_7654_3210u64];
                let mut state = [0u64; 4];
                let expected_src_low = if dst_reg == src_reg { dst_val[0] } else { src_val[0] };
                let expected = [ref_insertq(dst_val[0], expected_src_low, len, idx), 0];
                f(&mut dst_val, &src_val, &mut state);
                assert_eq!(dst_val, expected, "insertq failed (dst={dst_reg}, src={src_reg}, len={len}, idx={idx})");
                assert_eq!(state[0], 0x1111_2222_3333_4444, "insertq clobbered rax");
                assert_eq!(state[1], 0x5555_6666_7777_8888, "insertq clobbered rcx");
                assert_eq!(state[2], 0x9999_AAAA_BBBB_CCCC, "insertq clobbered rdx");
                assert_eq!(state[3] & 1, 1, "insertq clobbered CF in RFLAGS");

                // Also test extrq on `dst_reg` with the same wrapper!
                let ex_stub = emit_extrq_imm(dst_reg, len, idx);
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        ex_stub.as_ptr(),
                        mem.ptr.add(stub_off),
                        ex_stub.len(),
                    );
                }
                let mut ex_val = [0xDEAD_BEEF_CAFE_BABEu64, 0x9988_7766_5544_3322u64];
                let mut ex_state = [0u64; 4];
                let ex_expected = [ref_extrq(ex_val[0], len, idx), 0];
                f(&mut ex_val, &src_val, &mut ex_state);
                assert_eq!(ex_val, ex_expected, "extrq failed (dst={dst_reg}, len={len}, idx={idx})");
                assert_eq!(ex_state[0], 0x1111_2222_3333_4444, "extrq clobbered rax");
                assert_eq!(ex_state[1], 0x5555_6666_7777_8888, "extrq clobbered rcx");
                assert_eq!(ex_state[2], 0x9999_AAAA_BBBB_CCCC, "extrq clobbered rdx");
                assert_eq!(ex_state[3] & 1, 1, "extrq clobbered CF in RFLAGS");
            }

            // AVX regression: seed destination YMM[255:128] with non-zero lanes before `insertq`
            // and `extrq` and verify the upper 128 bits survive untouched (legacy SSE semantics).
            if std::is_x86_feature_detected!("avx") {
                let emit_vmovdqu_load_gpr = |b: &mut Vec<u8>, ymm: u8, gpr: u8| {
                    debug_assert!(ymm < 16 && gpr < 8);
                    let vex1 = if ymm < 8 { 0xE1 } else { 0x61 };
                    let modrm = ((ymm & 7) << 3) | gpr;
                    b.extend_from_slice(&[0xC4, vex1, 0x7E, 0x6F, modrm]);
                };
                let emit_vmovdqu_store_gpr = |b: &mut Vec<u8>, gpr: u8, ymm: u8| {
                    debug_assert!(ymm < 16 && gpr < 8);
                    let vex1 = if ymm < 8 { 0xE1 } else { 0x61 };
                    let modrm = ((ymm & 7) << 3) | gpr;
                    b.extend_from_slice(&[0xC4, vex1, 0x7E, 0x7F, modrm]);
                };

                for &(dst_reg, src_reg, len, idx) in &cases {
                    // Wrapper: fn(dst_ymm: *mut [u64; 4], src_ymm: *const [u64; 4])
                    let mut w = Vec::new();
                    w.extend_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp, 40
                    // Save Win64 callee-saved XMM low halves before modifying YMM registers.
                    emit_movups_store_rsp(&mut w, dst_reg, 0);
                    emit_movups_store_rsp(&mut w, src_reg, 16);
                    emit_vmovdqu_load_gpr(&mut w, src_reg, 2); // vmovdqu ymm_src, [rdx]
                    emit_vmovdqu_load_gpr(&mut w, dst_reg, 1); // vmovdqu ymm_dst, [rcx]
                    let call_pos = w.len();
                    let rel = (stub_va as i64 - (mem.ptr as usize + call_pos + 5) as i64) as i32;
                    w.push(0xE8);
                    w.extend_from_slice(&rel.to_le_bytes());
                    emit_vmovdqu_store_gpr(&mut w, 1, dst_reg); // vmovdqu [rcx], ymm_dst
                    w.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper before legacy SSE restore
                    emit_movups_load_rsp(&mut w, src_reg, 16);
                    emit_movups_load_rsp(&mut w, dst_reg, 0);
                    w.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]); // add rsp, 40; ret
                    decode_all_valid(&w, mem.ptr as u64);

                    let f: extern "C" fn(*mut [u64; 4], *const [u64; 4]) =
                        unsafe { std::mem::transmute(mem.ptr) };

                    let stub = emit_insertq_imm(dst_reg, src_reg, len, idx);
                    unsafe {
                        std::ptr::copy_nonoverlapping(w.as_ptr(), mem.ptr, w.len());
                        std::ptr::copy_nonoverlapping(stub.as_ptr(), mem.ptr.add(stub_off), stub.len());
                    }
                    let mut dst_ymm = [
                        0xDEAD_BEEF_CAFE_BABEu64,
                        0x1122_3344_5566_7788u64,
                        0xAAAA_BBBB_CCCC_DDDDu64,
                        0x5555_6666_7777_8888u64,
                    ];
                    let src_ymm = [
                        0x0123_4567_89AB_CDEFu64,
                        0xFEDC_BA98_7654_3210u64,
                        0x1357_2468_9ACE_BDF0u64,
                        0x0FDB_ECA9_8642_7531u64,
                    ];
                    let expected_src_low = if dst_reg == src_reg { dst_ymm[0] } else { src_ymm[0] };
                    let expected_ins = [
                        ref_insertq(dst_ymm[0], expected_src_low, len, idx),
                        0,
                        0xAAAA_BBBB_CCCC_DDDDu64,
                        0x5555_6666_7777_8888u64,
                    ];
                    f(&mut dst_ymm, &src_ymm);
                    assert_eq!(
                        dst_ymm, expected_ins,
                        "insertq corrupted YMM[255:128] or result (dst={dst_reg}, src={src_reg}, len={len}, idx={idx})"
                    );

                    let ex_stub = emit_extrq_imm(dst_reg, len, idx);
                    unsafe {
                        std::ptr::copy_nonoverlapping(ex_stub.as_ptr(), mem.ptr.add(stub_off), ex_stub.len());
                    }
                    let mut ex_ymm = [
                        0xDEAD_BEEF_CAFE_BABEu64,
                        0x9988_7766_5544_3322u64,
                        0xCAFE_F00D_1234_5678u64,
                        0x9ABC_DEF0_FEED_FACEu64,
                    ];
                    let expected_ex = [
                        ref_extrq(ex_ymm[0], len, idx),
                        0,
                        0xCAFE_F00D_1234_5678u64,
                        0x9ABC_DEF0_FEED_FACEu64,
                    ];
                    f(&mut ex_ymm, &src_ymm);
                    assert_eq!(
                        ex_ymm, expected_ex,
                        "extrq corrupted YMM[255:128] or result (dst={dst_reg}, len={len}, idx={idx})"
                    );
                }
            }
        }
    }
}
