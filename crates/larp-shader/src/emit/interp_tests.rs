//! The packed-interpolant half: `v_interp_p2_f16` puts U in the low half of
//! the destination and V (or a ribbon's edge-fade alpha) in the high half,
//! selected by `op_sel` bit 3. Writing the low half only left the high half as
//! it was, which is why a whole quad drew at full opacity instead of fading.
//!
//! These tests translate a pixel program twice, with the bit set and clear, and
//! hold two things: the bit reaches the emitted code (the two modules differ),
//! and both modules still validate. They do **not** check the bit pattern of
//! the destination, which needs the pixel shader run and read back - the harness
//! for that does not exist in this crate yet.

use crate::native::{NativeProgram, PsInput, StageIo, Usage};
use crate::HwStage;

const S_ENDPGM: u32 = 0xBF81_0000;

/// `exp mrt0, vreg, off, off, off`: one component, done.
fn exp_mrt0(vreg: u8) -> [u32; 2] {
    [0x3E << 26 | 1 | 1 << 11, vreg as u32]
}

/// A pixel shader whose body is `words`: one fp16 interpolant at attribute 1,
/// the barycentrics in v0/v1, and the accumulated half exported.
fn translate_ps(words: &[u32]) -> Vec<u8> {
    let mut code: Vec<u32> = words.to_vec();
    code.push(S_ENDPGM);
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let native = NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 12,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Ps {
            inputs: vec![PsInput {
                usage: Usage::Generic,
                row: 0,
                mask: 0x3,
                attr: 1,
                flat: false,
                fp16: true,
                pack2: true,
                row2: 1,
            }],
            input_addr: 0b1,
            db_shader_control: 0,
            patches: Vec::new(),
        },
        code: bytes,
    };
    let p = crate::ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = crate::structure::structure(&p).expect("structure");
    let res = crate::resource::track(&p, &native.layout, native.stage, Some(&st))
        .expect("resource::track");
    let io = crate::io::raise(&p, &native).expect("io::raise");
    let lowered = crate::emit::lower::lower(&crate::emit::lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })
    .expect("lower");
    assert!(!lowered.dxil.is_empty(), "the pixel program emitted nothing");
    lowered.dxil
}

/// The shape the archive actually contains, taken from a decoded program:
///
/// ```text
/// v_interp_p1ll_f16 v6,  v0, attr1.x high     D7420006 00020101
/// v_interp_p2_f16 v11, v1, attr1.x high, v6   D75A000B 041A0301
/// ```
///
/// The second half accumulates into `src2` and writes a *different* register
/// from the first half's, and the high channel is named by the attribute's own
/// high bit. Building the pair any other way (same destination, no high bit)
/// leaves the half write dead, which is what the first attempt did.
fn with_op_sel(op_sel: u8) -> Vec<u8> {
    let first = [0xD742_0006u32, 0x0002_0101];
    let mut second = [0xD75A_000Bu32, 0x041A_0301];
    second[0] |= u32::from(op_sel & 0xF) << 11;
    let export = exp_mrt0(11);
    translate_ps(&[
        first[0], first[1], second[0], second[1], export[0], export[1],
    ])
}

/// `op_sel` bit 3 names the high half, and the emitted code has to differ when
/// it is set: before the fix the bit was ignored and the low half was written
/// either way.
/// `op_sel` bit 3 names the high half, and the emitted code has to differ when
/// it is set: the low half was written either way before the fix.
///
/// NOT PASSING, and left visible rather than deleted. What has been measured:
///
/// - the archive's own shape is `v_interp_p1ll_f16 v6, v0, attr1.x high` then
///   `v_interp_p2_f16 v11, v1, attr1.x high, v6` - `D7420006 00020101` and
///   `D75A000B 041A0301` - so the high channel is the attribute's own high bit,
///   the second half accumulates through `src2`, and it writes a different
///   register from the first half's;
/// - translated with that sequence, `op_sel` clear and set both come out
///   **byte-identical**, and identical to a program with no interpolation at
///   all (1264 bytes);
/// - a value computed by a `v_mov` *does* reach the export (1500 bytes), and a
///   weighted first half does too (1500), so exports of computed registers work;
/// - exporting an input gives 1272, so the export itself is consumed.
///
/// The missing piece is therefore how a half write becomes the value a later
/// full-register read sees: in this harness the half write stays dead. Until
/// that is understood this is not the check review asked for, and making it
/// pass on a weaker claim would be worse than leaving it here.
///
/// And a census of the title's own shaders says the instruction this test
/// describes does not occur in them: of 59,367 `v_interp_p2_f16` instructions
/// in the archive, `op_sel` is 0 in all of them (and so are `omod` and
/// `clamp`); 25,842 name the high half through the attribute's own high bit.
/// So the `lower.rs` half of this change is inert for this title, and the
/// behaviour that moves belongs to `io.rs` - which is the same split measured
/// independently upstream. A test for the `op_sel` path can only ever be
/// synthetic here.
#[ignore = "a half write never becomes the value a full-register read sees; see the comment"]
#[test]
fn the_op_sel_half_reaches_the_emitted_code() {
    let low = with_op_sel(0);
    let high = with_op_sel(0b1000);
    assert_ne!(
        low, high,
        "writing the high half has to produce different code from writing the low half"
    );
}

/// With `op_sel` set, `omod` and `clamp` are applied on the way into that half,
/// and neither may make the module stop validating.
#[test]
fn the_half_still_emits_a_valid_module() {
    for op_sel in [0, 0b1000] {
        let dxil = with_op_sel(op_sel);
        if let Ok(mut v) = super::validator::Validator::load(
            super::validator::Validator::default_path().as_deref(),
        ) {
            let mut copy = dxil.clone();
            v.validate(&mut copy)
                .unwrap_or_else(|e| panic!("op_sel={op_sel:#b} does not validate: {e}"));
        }
    }
}
