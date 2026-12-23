//! Floating-point coprocessor timing on a 68020 or 68030: the overall
//! execution times of the MC68881 (section 8.5.1 of the MC68881/MC68882
//! user's manual), cache case, coprocessor and CPU at the same clock.
//!
//! The manual's assumption is that each instruction waits for the previous
//! one. An MC68882 overlaps them and is faster in a sequence.

use super::mode::{Full, Indirect, Insn, Mode, Width};
use super::{Ea, Timing, is_fp_condition};

/// Effective address time (table 8-1); the operand transfer is part of the
/// instruction's.
fn ea_time(mode: Mode) -> u32 {
    match mode {
        Mode::Simple(ea) => match ea {
            Ea::Dn | Ea::An | Ea::Imm => 0,
            Ea::Ind | Ea::Disp | Ea::PcDisp | Ea::AbsW => 2,
            Ea::PostInc | Ea::PreDec => 6,
            Ea::AbsL | Ea::Index | Ea::PcIndex => 4,
        },
        Mode::Full(Full {
            based: true,
            index: true,
            bd: Width::Word,
            indirect: Indirect::None,
            ..
        }) => 6,
        Mode::Full(f) => match f.indirect {
            Indirect::None => [6, 8, 14][f.bd as usize],
            Indirect::Pre(od) | Indirect::Post(od) => {
                [[11, 11, 13], [13, 13, 15], [19, 19, 21]][f.bd as usize][od as usize]
            }
        },
    }
}

/// Register to register time and whether it has two operands (table 8-2).
fn arithmetic(m: &str) -> Option<(u32, bool)> {
    Some(match m {
        "fabs" | "fneg" => (35, false),
        "facos" => (625, false),
        "fadd" | "fsub" => (51, true),
        "fasin" | "flog10" | "flog2" => (581, false),
        "fatan" => (403, false),
        "fatanh" => (693, false),
        "fcmp" => (33, true),
        "fcos" | "fsin" => (391, false),
        "fcosh" => (607, false),
        "fdiv" => (103, true),
        "fetox" => (497, false),
        "fetoxm1" => (545, false),
        "fgetexp" => (45, false),
        "fgetman" => (31, false),
        "fint" | "fintrz" => (55, false),
        "flogn" => (525, false),
        "flognp1" => (571, false),
        "fmod" => (70, true),
        "fmove" | "ftst" => (33, false),
        "fmul" => (71, true),
        "frem" => (100, true),
        "fscale" => (41, true),
        "fsgldiv" => (69, true),
        "fsglmul" => (59, true),
        "fsincos" => (451, false),
        "fsinh" => (687, false),
        "fsqrt" => (107, false),
        "ftan" => (473, false),
        "ftanh" => (661, false),
        "ftentox" | "ftwotox" => (567, false),
        _ => return None,
    })
}

fn is_fp_reg(op: &str) -> bool {
    matches!(op.as_bytes(), [b'f', b'p', b'0'..=b'7'])
}

fn is_control(op: &str) -> bool {
    op.split('/')
        .all(|r| matches!(r, "fpcr" | "fpsr" | "fpiar"))
}

pub(super) fn timing(i: &Insn) -> Option<Timing> {
    let m = i.m.strip_prefix('f')?;
    let fixed = |c: u32| {
        let mut timing = Timing::fixed(c);
        timing.detail.push_str(" with a 68881");
        Some(timing)
    };
    let mem = |op: usize| Some(ea_time(i.mode(op)?));
    let is_reg = |op: usize| i.mode(op).is_some_and(Mode::is_reg);

    match m {
        "nop" => return fixed(18),
        "movecr" => return fixed(29),
        "save" | "restore" => {
            let ea = mem(0)?;
            let (null, idle) = if m == "save" { (16, 52) } else { (21, 57) };
            return Some(Timing::either(
                null + ea,
                "for a null frame",
                idle + ea,
                "for an idle frame of a 68881",
            ));
        }
        "move" | "movem" if is_control(i.op(0)) || is_control(i.op(1)) => {
            let (list, ea, store) = if is_control(i.op(0)) {
                (i.op(0), 1, true)
            } else {
                (i.op(1), 0, false)
            };
            let n = list.split('/').count() as u32;
            let immediate = i.mode(ea)? == Mode::Simple(Ea::Imm);
            return fixed(match (n, is_reg(ea), store) {
                (1, true, true) => 31,
                (1, true, false) => 28,
                (1, false, _) if immediate => 30,
                (1, false, _) => 33 + mem(ea)?,
                _ if immediate => 25 + 6 * n,
                _ => 27 + 6 * n + mem(ea)?,
            });
        }
        "movem" => {
            let store = i.mode(1).is_some_and(|m| !m.is_reg()) && !i.op(1).starts_with("fp");
            let (list, ea) = if store { (0, 1) } else { (1, 0) };
            let (base, dynamic, per) = if store { (37, 51, 25) } else { (35, 49, 31) };
            let ea = mem(ea)?;
            return match super::fp_register_count(i.op(list)) {
                Some(n) => fixed(base + per * n + ea),
                None => {
                    let min = dynamic + ea;
                    Some(Timing::range(
                        min,
                        min + 8 * per,
                        format!("{min}+{per}n"),
                        format!("{min}+{per}n cycles with a 68881, n = registers in the list"),
                    ))
                }
            };
        }
        _ => {}
    }
    if is_fp_condition(m, "b") {
        return Some(Timing::either(20, "taken", 18, "not taken"));
    }
    if is_fp_condition(m, "db") {
        return Some(Timing::either(
            20,
            "looping or if true",
            24,
            "when the count expires",
        ));
    }
    if is_fp_condition(m, "trap") {
        let (no, yes) = match i.size {
            "w" => (20, 41),
            "l" => (22, 43),
            _ => (18, 39),
        };
        return Some(Timing::either(no, "without trap", yes, "when it traps"));
    }
    if is_fp_condition(m, "s") {
        return match i.mode(0)? {
            Mode::Simple(Ea::Dn) => fixed(18),
            Mode::Simple(Ea::PostInc | Ea::PreDec) => fixed(22),
            mode => fixed(20 + ea_time(mode)),
        };
    }

    if m == "move" && is_fp_reg(i.op(0)) && !is_fp_reg(i.op(1)) {
        // A k-factor in a data register takes 14 clocks more.
        let (ea, k) = match i.op(1).split_once('{') {
            Some((ea, k)) => (Mode::parse(ea)?, if k.starts_with('d') { 14 } else { 0 }),
            None => (i.mode(1)?, 0),
        };
        let store = match i.size {
            "b" | "w" | "l" => 100,
            "s" => 80,
            "d" => 86,
            "x" | "" => 72,
            "p" => 2002,
            _ => return None,
        };
        return fixed(store + k + ea_time(ea) - if ea.is_reg() { 2 } else { 0 });
    }

    let (register, dyadic) = arithmetic(i.m)?;
    if is_fp_reg(i.op(0)) {
        return fixed(register);
    }
    let src = i.mode(0)?;
    let convert = match i.size {
        "b" | "w" | "l" => 27,
        "s" => 19,
        "d" => 25,
        "x" | "" => 23,
        "p" => 837,
        _ => return None,
    };
    // A second operand costs two clocks more, except in packed decimal.
    let convert = convert + if dyadic && i.size != "p" { 2 } else { 0 };
    let from_dn = if src.is_reg() { 5 } else { 0 };
    fixed(register + convert + ea_time(src) - from_dn)
}
