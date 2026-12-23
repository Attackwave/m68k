//! MC68010 instruction timing where it differs from the 68000 (section 9 of
//! the M68000 user's manual).

use super::mode::{Insn, Mode};
use super::{Ea, Timing, is_bcc, is_dbcc, is_scc};

/// Effective address time without the operand fetch (table 9-1).
fn no_fetch(ea: Ea) -> Option<u32> {
    Some(match ea {
        Ea::Ind => 2,
        Ea::PostInc | Ea::PreDec | Ea::Disp | Ea::AbsW => 4,
        Ea::Index | Ea::AbsL => 8,
        _ => return None,
    })
}

/// Mnemonics this module knows, so that an operand form it has no time for
/// is not given the 68000's.
pub(super) fn is_different(m: &str) -> bool {
    matches!(m, "moves" | "movec" | "rtd" | "bkpt") || is_scc(m) || is_bcc(m) || is_dbcc(m)
}

pub(super) fn timing(i: &Insn) -> Option<Timing> {
    let ea = |op: usize| match i.mode(op)? {
        Mode::Simple(ea) => Some(ea),
        Mode::Full(_) => None,
    };
    let long = i.long();
    let fixed = |c| Some(Timing::fixed(c));
    match i.m {
        "move" | "movea" => match (i.op(0), i.op(1)) {
            ("sr" | "ccr", _) => match ea(1)? {
                Ea::Dn => fixed(4),
                mem => fixed(8 + no_fetch(mem)?),
            },
            ("usp", _) | (_, "usp") => fixed(6),
            _ if long && ea(0)?.is_reg() && ea(1)? == Ea::PreDec => fixed(14),
            _ => None,
        },
        "add" | "sub" | "and" | "or" | "eor" | "cmp" | "adda" | "suba" | "cmpa"
            if long && ea(1)?.is_reg() =>
        {
            fixed(6 + ea(0)?.calc(true))
        }
        "addi" | "subi" | "andi" | "ori" | "eori" | "cmpi" => {
            if matches!(i.op(1), "sr" | "ccr") {
                return fixed(16);
            }
            match (ea(1)?, long, i.m) {
                (Ea::Dn, true, "cmpi") => fixed(12),
                (Ea::Dn, true, _) => fixed(14),
                _ => None,
            }
        }
        "addq" | "subq" if ea(1)? == Ea::An => fixed(if long { 8 } else { 4 }),
        "mulu" | "muls" => Some(Timing::at_most(42 + ea(0)?.calc(false))),
        "divu" => Some(Timing::at_most(108 + ea(0)?.calc(false))),
        "divs" => Some(Timing::at_most(122 + ea(0)?.calc(false))),
        "clr" => {
            // CLR no longer reads its operand.
            let mem = match ea(0)? {
                Ea::Dn => return None,
                Ea::Ind | Ea::PostInc => 8,
                Ea::PreDec => 10,
                Ea::Disp | Ea::AbsW => 12,
                Ea::Index | Ea::AbsL => 16,
                _ => return None,
            };
            fixed(mem + if long { 4 } else { 0 })
        }
        "tas" => match ea(0)? {
            Ea::Dn => fixed(4),
            mem => fixed(14 + no_fetch(mem)?),
        },
        _ if is_scc(i.m) => match ea(0)? {
            Ea::Dn => fixed(4),
            mem => fixed(8 + no_fetch(mem)?),
        },
        "bclr" if ea(1)? != Ea::Dn => {
            let base = if ea(0)? == Ea::Dn { 10 } else { 14 };
            fixed(base + ea(1)?.calc(false))
        }
        _ if is_bcc(i.m) => Some(Timing::either(
            10,
            "taken",
            if i.size == "w" { 10 } else { 6 },
            "not taken",
        )),
        _ if is_dbcc(i.m) => Some(Timing::range(
            10,
            16,
            "10/16".into(),
            "10 cycles looping, 16 when the count expires, 10 when the condition is true".into(),
        )),
        "addx" | "subx" if long && ea(0)? == Ea::Dn => fixed(6),
        "moves" => {
            let mem = if ea(0)?.is_reg() { ea(1)? } else { ea(0)? };
            let base = match mem {
                Ea::Ind => 18,
                Ea::PostInc | Ea::PreDec | Ea::Disp | Ea::AbsW => 20,
                Ea::Index | Ea::AbsL => 24,
                _ => return None,
            };
            fixed(base + if long { 4 } else { 0 })
        }
        "movec" => fixed(if i.mode(0).is_some_and(Mode::is_reg) {
            10
        } else {
            12
        }),
        "chk" => {
            let ea = ea(0)?.calc(false);
            Some(Timing::either(
                8 + ea,
                "without trap",
                44 + ea,
                "when it traps",
            ))
        }
        "rtd" => fixed(16),
        "rte" => fixed(24),
        "reset" => fixed(130),
        "trap" | "illegal" => fixed(38),
        "bkpt" => fixed(45),
        _ => None,
    }
}
