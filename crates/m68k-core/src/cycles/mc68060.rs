//! MC68060 instruction timing (section 10 of the M68060 user's manual).
//!
//! Clocks of an instruction that is issued alone, all accesses hitting the
//! caches. Instructions the 68060 leaves to emulation software have none.

use super::mode::{Indirect, Insn, Mode};
use super::{Ea, Timing, is_bcc, is_dbcc, is_fp_condition, is_scc, register_count};

/// Effective address calculation time (table 10-5).
fn ea_time(mode: Mode) -> u32 {
    match mode {
        Mode::Simple(_) => 0,
        Mode::Full(f) if f.indirect == Indirect::None => 1,
        Mode::Full(_) => 3,
    }
}

/// Extra time of the instructions whose tables charge a clock for operands
/// other than a register, `(An)`, `(An)+` and `-(An)`; `plain_disp` when
/// `(d16,An)` is free as well.
fn addressed(mode: Mode, plain_disp: bool) -> u32 {
    match mode {
        Mode::Simple(Ea::Dn | Ea::An | Ea::Ind | Ea::PostInc | Ea::PreDec) => 0,
        Mode::Simple(Ea::Disp | Ea::PcDisp) if plain_disp => 0,
        Mode::Simple(_) => 1,
        Mode::Full(_) => 1 + ea_time(mode),
    }
}

pub(super) fn timing(i: &Insn) -> Option<Timing> {
    let fixed = |c| Some(Timing::fixed(c));
    let with_ea = |c: u32, op: usize| Some(Timing::fixed(c + ea_time(i.mode(op)?)));
    let long = i.long();
    match i.m {
        "move" | "movea" => {
            match (i.op(0), i.op(1)) {
                (_, "ccr") => return with_ea(1, 0),
                (_, "sr") => return with_ea(12, 0),
                ("ccr" | "sr", _) => return with_ea(1, 1),
                ("usp", _) => return fixed(1),
                (_, "usp") => return fixed(2),
                _ => {}
            }
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            let base = if dst.is_reg() || src.is_reg() {
                1
            } else if src == Mode::Simple(Ea::Imm) {
                1 + u32::from(addressed(dst, false) > 0)
            } else {
                2
            };
            fixed(base + ea_time(src) + ea_time(dst))
        }
        "moveq" | "swap" | "ext" | "extb" | "exg" => fixed(1),
        "add" | "sub" | "and" | "or" | "eor" | "cmp" | "adda" | "suba" | "cmpa" => {
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            if src == Mode::Simple(Ea::Imm) && !dst.is_reg() {
                return fixed(1 + addressed(dst, false));
            }
            // An address register that is also the auto-modified base costs
            // a clock.
            let clash = dst == Mode::Simple(Ea::An)
                && matches!(src, Mode::Simple(Ea::PostInc | Ea::PreDec))
                && i.op(0).contains(i.op(1));
            fixed(1 + u32::from(clash) + ea_time(src) + ea_time(dst))
        }
        "addi" | "subi" | "andi" | "ori" | "eori" | "cmpi" => match (i.op(1), i.m) {
            ("ccr", _) => fixed(1),
            ("sr", "ori") => fixed(5),
            ("sr", _) => fixed(12),
            _ => fixed(1 + addressed(i.mode(1)?, false)),
        },
        "addq" | "subq" => with_ea(1, 1),
        "clr" | "neg" | "negx" | "not" | "nbcd" | "tst" => with_ea(1, 0),
        "tas" => with_ea(if i.mode(0)?.is_reg() { 1 } else { 17 }, 0),
        _ if is_scc(i.m) => with_ea(1, 0),
        "mulu" | "muls" | "divu" | "divs" | "divul" | "divsl" => {
            let src = i.mode(0)?;
            // The 64-bit product and dividend are emulated.
            if long && i.op(1).contains(':') && !i.m.ends_with('l') {
                return None;
            }
            let wide = long || i.m.ends_with('l');
            let ea = if wide {
                addressed(src, true)
            } else {
                ea_time(src)
            };
            match (i.m.starts_with("mul"), wide) {
                (true, _) => fixed(2 + ea),
                (false, true) => fixed(38 + ea),
                (false, false) => Some(Timing::at_most(22 + ea)),
            }
        }
        "asl" | "asr" | "lsl" | "lsr" | "rol" | "ror" | "roxl" | "roxr" => {
            with_ea(1, i.ops.len().checked_sub(1)?)
        }
        "btst" | "bchg" | "bclr" | "bset" => {
            if i.mode(0)? == Mode::Simple(Ea::Imm) {
                fixed(1 + addressed(i.mode(1)?, false))
            } else {
                with_ea(1, 1)
            }
        }
        "bftst" | "bfchg" | "bfclr" | "bfset" | "bfextu" | "bfexts" | "bfffo" | "bfins" => {
            let op = usize::from(i.m == "bfins");
            let (four, five) = match i.m {
                "bftst" | "bfextu" | "bfexts" => (6, 8),
                "bfffo" => (9, 11),
                "bfins" => (6, 6),
                _ => (8, 12),
            };
            let ea = addressed(i.field_mode(op)?, true);
            if let Some(wide) = i.field_spans_five(op) {
                return fixed(ea + if wide { five } else { four });
            }
            Some(Timing::either(
                four + ea,
                "within four bytes",
                five + ea,
                "across five",
            ))
        }
        "bra" => predicted(0, 3),
        "bsr" => predicted(1, 3),
        _ if is_bcc(i.m) => Some(Timing::range(
            0,
            7,
            "0-7".into(),
            "0 cycles taken as predicted, 1 not taken, 7 mispredicted".into(),
        )),
        "dbra" | "dbf" => Some(Timing::range(
            1,
            7,
            "1/7".into(),
            "1 cycle as predicted, 7 mispredicted".into(),
        )),
        _ if is_dbcc(i.m) => Some(Timing::range(
            2,
            8,
            "2/8".into(),
            "2 cycles as predicted, 8 mispredicted".into(),
        )),
        "jmp" | "jsr" => {
            let mode = i.mode(0)?;
            match mode {
                Mode::Simple(Ea::PcDisp | Ea::AbsW | Ea::AbsL) => {
                    predicted(u32::from(i.m == "jsr"), 3)
                }
                _ => fixed(5 + ea_time(mode)),
            }
        }
        "rts" | "rtd" => fixed(7),
        "rtr" => fixed(8),
        "rte" => fixed(17),
        "lea" => with_ea(1, 0),
        "pea" => match i.mode(0)? {
            Mode::Simple(Ea::Disp | Ea::Index | Ea::PcIndex) => fixed(2),
            Mode::Full(f) if f.pc => with_ea(1, 0),
            Mode::Full(_) => with_ea(2, 0),
            _ => fixed(1),
        },
        "movem" => {
            let (n, mem) = match (register_count(i.op(0)), register_count(i.op(1))) {
                (Some(n), None) => (n, i.mode(1)?),
                (None, Some(n)) => (n, i.mode(0)?),
                _ => return None,
            };
            fixed(n + addressed(mem, true))
        }
        "moves" => {
            let mem = if i.mode(0)?.is_reg() { 1 } else { 0 };
            fixed(1 + addressed(i.mode(mem)?, true))
        }
        "movec" => {
            let to = i.mode(0).is_some_and(Mode::is_reg);
            let reg = i.op(if to { 1 } else { 0 });
            // Register to control register takes a clock more.
            let base = match reg {
                "sfc" | "dfc" | "usp" | "vbr" | "pcr" => 11,
                _ => 14,
            };
            fixed(base + u32::from(to))
        }
        "move16" => Some(Timing::range(
            11,
            18,
            "11-18".into(),
            "18 cycles, 11 if the source is in the data cache".into(),
        )),
        "abcd" | "sbcd" | "addx" | "subx" => fixed(if i.mode(0)?.is_reg() { 1 } else { 2 }),
        "cmpm" | "pack" | "unpk" => fixed(2),
        "cas" => {
            let mode = i.mode(2)?;
            let extra = match mode {
                Mode::Simple(Ea::Disp) => 0,
                _ => addressed(mode, true),
            };
            fixed(19 + extra)
        }
        "chk" => with_ea(2, 0),
        "link" => fixed(2),
        "unlk" => fixed(1),
        "nop" => fixed(9),
        "stop" => fixed(8),
        "lpstop" => fixed(15),
        "reset" => fixed(520),
        "trap" | "illegal" => fixed(19),
        "trapv" => no_trap(),
        _ if i.m.strip_prefix("trap").is_some_and(super::is_condition) => no_trap(),
        "cinva" => Some(Timing::at_most(17)),
        "cinvl" => Some(Timing::at_most(18)),
        "cinvp" => Some(Timing::at_most(274)),
        "cpusha" => Some(Timing::at_most(5394)),
        "cpushl" => Some(Timing::at_most(26)),
        "cpushp" => Some(Timing::at_most(2838)),
        "plpar" | "plpaw" => Some(Timing::either(15, "on an ATC hit", 28, "on a miss")),
        "pflush" | "pflushn" => fixed(18),
        "pflusha" | "pflushan" => fixed(33),
        _ => fpu(i),
    }
}

fn predicted(cached: u32, first: u32) -> Option<Timing> {
    Some(Timing::range(
        cached,
        first,
        format!("{cached}/{first}"),
        format!("{cached} cycles from the branch cache, {first} the first time"),
    ))
}

fn no_trap() -> Option<Timing> {
    let mut timing = Timing::fixed(1);
    timing.detail = "1 cycle without trap".into();
    Some(timing)
}

/// Floating-point instructions (table 10-25), those done in hardware.
fn fpu(i: &Insn) -> Option<Timing> {
    let m = i.m.strip_prefix('f')?;
    let fixed = |c| Some(Timing::fixed(c));
    let fp = |op: usize| i.op(op).starts_with("fp") && !i.op(op).starts_with("fpc");
    let control = |op: usize| matches!(i.op(op), "fpcr" | "fpsr" | "fpiar");
    // Clocks above the FPn or (An) column.
    let ea = |mode: Mode| match mode {
        Mode::Simple(Ea::Dn) => 2,
        Mode::Simple(Ea::An) => 2,
        other => addressed(other, true),
    };
    if i.size == "p" {
        return None;
    }
    // Table notes: converting an integer operand outside the FPU takes
    // three clocks, an extended one two, a double immediate one.
    let convert = |mode: Mode| match i.size {
        "b" | "w" | "l" => 3,
        "x" | "" => 2,
        "d" if mode == Mode::Simple(Ea::Imm) => 1,
        _ => 0,
    };
    let control_list = |op: usize| {
        matches!(
            i.op(op).split_once('/'),
            Some(("fpcr" | "fpsr" | "fpiar", _))
        )
    };
    // Listed for (An) only.
    let at_an =
        |op: usize, c: u32| (i.mode(op)? == Mode::Simple(Ea::Ind)).then(|| Timing::fixed(c));
    if is_fp_condition(m, "b") {
        return Some(Timing::range(
            2,
            8,
            "2/8".into(),
            "2 cycles as predicted, 8 mispredicted".into(),
        ));
    }
    match m {
        "save" => return at_an(0, 3),
        "restore" => return at_an(0, 6),
        "movem" if control_list(1) => return at_an(0, 7),
        "movem" if control_list(0) => return at_an(1, 5),
        "move" | "movem" if control(1) => return fixed(6 + ea(i.mode(0)?)),
        "move" | "movem" if control(0) => return fixed(2 + ea(i.mode(1)?)),
        "movem" => {
            let (list, mem) = if fp(0) { (0, 1) } else { (1, 0) };
            let n = super::fp_register_count(i.op(list))?;
            return fixed(1 + 3 * n + addressed(i.mode(mem)?, true));
        }
        _ => {}
    }
    let (op, rounded) = match m.strip_prefix(['s', 'd']) {
        Some(rest @ ("add" | "sub" | "mul" | "div" | "sqrt" | "move" | "abs" | "neg")) => {
            (rest, true)
        }
        _ => (m, false),
    };
    if op == "move" && !rounded && fp(0) && !fp(1) {
        let dst = i.mode(1)?;
        return fixed(1 + ea(dst) + convert(dst));
    }
    let base = match op {
        "abs" | "neg" | "cmp" | "move" | "tst" => 1,
        "add" | "sub" | "mul" | "sglmul" | "int" | "intrz" => 3,
        "div" | "sgldiv" => 37,
        "sqrt" => 68,
        _ => return None,
    };
    if fp(0) {
        return fixed(base);
    }
    let src = i.mode(0)?;
    let extra = match (op, src) {
        ("move" | "tst" | "sub" | "int" | "intrz", Mode::Simple(Ea::Imm)) => 0,
        ("int" | "intrz", Mode::Simple(Ea::Dn)) => 1,
        ("int" | "intrz", Mode::Simple(_)) => 0,
        _ => ea(src),
    };
    fixed(base + extra + convert(src))
}
