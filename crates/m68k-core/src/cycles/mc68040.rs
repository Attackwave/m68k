//! MC68040 instruction timing (section 10 of the M68040 user's manual).
//!
//! The manual gives the clocks an instruction holds the `<ea>` calculate
//! stage and the execute stage, the latter split into a lead time, during
//! which the instruction may be waiting for its predecessor, and a base time.
//! An instruction in a running pipeline therefore costs the longer of the
//! `<ea>` calculate time and the base time; that is the figure reported.
//! All accesses are assumed to hit the caches.

mod tables;

use super::mode::{Indirect, Insn, Mode, Width};
use super::{Ea, Timing, is_bcc, is_dbcc, is_fp_condition, is_scc, register_kinds};
use tables::*;

/// Stage occupancy of one instruction.
#[derive(Clone, Copy)]
struct Stages {
    calc: u32,
    lead: u32,
    base: u32,
}

fn st(calc: u32, lead: u32, base: u32) -> Stages {
    Stages { calc, lead, base }
}

impl Stages {
    fn cost(self) -> u32 {
        self.calc.max(self.base)
    }

    fn plus(self, calc: u32, execute: u32) -> Stages {
        st(self.calc + calc, self.lead, self.base + execute)
    }

    fn describe(self) -> String {
        let execute = match self.lead {
            0 => self.base.to_string(),
            lead => format!("{lead}L+{}", self.base),
        };
        format!("ea calculate {}, execute {execute}", self.calc)
    }

    fn timing(self) -> Timing {
        let mut timing = Timing::fixed(self.cost());
        timing.detail = format!("{} ({})", timing.detail, self.describe());
        timing
    }
}

/// Table row of an operand, and whether the one-clock penalty for a PC base
/// in the full format applies.
fn row(mode: Mode) -> (usize, bool) {
    match mode {
        Mode::Simple(ea) => (
            match ea {
                Ea::Dn => 0,
                Ea::An => 1,
                Ea::Ind => 2,
                Ea::PostInc => 3,
                Ea::PreDec => 4,
                Ea::Disp => 5,
                Ea::PcDisp => 6,
                Ea::AbsW | Ea::AbsL => 7,
                Ea::Imm => 8,
                Ea::Index => 9,
                Ea::PcIndex => 10,
            },
            false,
        ),
        Mode::Full(f) => (
            match f.indirect {
                Indirect::None if f.bd == Width::Null => 11,
                Indirect::None => 12,
                Indirect::Pre(Width::Null) => 13,
                Indirect::Pre(_) => 14,
                Indirect::Post(Width::Null) => 15,
                Indirect::Post(_) => 16,
            },
            f.pc,
        ),
    }
}

fn look(table: &Table, mode: Mode) -> Option<Stages> {
    let (row, pc) = row(mode);
    // Some tables have no line for a base and index without displacement.
    let row = if row == 11 && table[11].0 == 0 {
        12
    } else {
        row
    };
    let (calc, lead, base) = table[row];
    if calc == 0 {
        return None;
    }
    let pc = u32::from(pc);
    Some(st(
        u32::from(calc) + pc,
        u32::from(lead) + pc,
        u32::from(base),
    ))
}

fn move_table(dst: Mode) -> Option<&'static Table> {
    Some(match row(dst).0 {
        0 => &MOVE_DN,
        2 => &MOVE_IND,
        3 => &MOVE_INC,
        4 => &MOVE_DEC,
        5 => &MOVE_DISP,
        7 => &MOVE_ABS,
        9 => &MOVE_IDX,
        11 | 12 => &MOVE_BD,
        13 => &MOVE_PRE,
        14 => &MOVE_PRE_OD,
        15 => &MOVE_POST,
        16 => &MOVE_POST_OD,
        _ => return None,
    })
}

pub(super) fn timing(i: &Insn) -> Option<Timing> {
    let table = |t: &Table, op: usize| Some(look(t, i.mode(op)?)?.timing());
    let memory_pair = |reg: Stages, mem: Stages| -> Option<Timing> {
        Some(if i.mode(0)?.is_reg() { reg } else { mem }.timing())
    };
    let simple = |s: Stages| Some(s.timing());
    let long = i.long();
    match i.m {
        "move" | "movea" => {
            let (src, dst) = (i.op(0), i.op(1));
            if dst == "ccr" {
                return table(&MOVE_TO_CCR, 0);
            }
            if dst == "sr" {
                return table(&MOVE_TO_SR, 0);
            }
            if src == "ccr" {
                return table(&MOVE_FROM_CCR, 1);
            }
            if src == "sr" {
                return table(&MOVE_FROM_SR, 1);
            }
            if src == "usp" {
                return simple(st(3, 2, 1));
            }
            if dst == "usp" {
                return simple(st(7, 1, 6));
            }
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            if dst == Mode::Simple(Ea::An) {
                // The MOVEA.L column equals MOVE to Dn but for two of the
                // indexed forms; MOVEA.W adds a clock unless the source is
                // Dn or immediate.
                let mut stages = match src {
                    Mode::Simple(Ea::Index) => st(4, 0, 4),
                    Mode::Full(f) if row(src).0 == 11 => {
                        let pc = u32::from(f.pc);
                        st(6 + pc, 1 + pc, 5)
                    }
                    _ => look(&MOVE_DN, src)?,
                };
                if !long && !matches!(src, Mode::Simple(Ea::Dn | Ea::Imm)) {
                    stages = stages.plus(0, 1);
                }
                return simple(stages);
            }
            let mut stages = look(move_table(dst)?, src)?;
            if let Mode::Full(f) = dst
                && f.pc
            {
                stages = stages.plus(1, 1);
            }
            simple(stages)
        }
        "moveq" => simple(st(1, 0, 1)),
        "add" | "sub" | "and" | "or" | "eor" | "cmp" | "adda" | "suba" | "cmpa" => {
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            let base = i.m.trim_end_matches('a');
            if dst == Mode::Simple(Ea::An) {
                return match base {
                    "add" => table(&ADDA, 0),
                    "sub" => table(&SUBA, 0),
                    // Only CMPA.L is listed.
                    _ if long => table(&CMPA, 0),
                    _ => None,
                };
            }
            if src == Mode::Simple(Ea::Imm) && !dst.is_reg() {
                return table(if base == "cmp" { &CMPI } else { &ADDI }, 1);
            }
            let ea = usize::from(!dst.is_reg());
            table(if base == "cmp" { &CMP } else { &ADD }, ea)
        }
        "addi" | "subi" | "andi" | "ori" | "eori" => match i.op(1) {
            "ccr" => simple(st(1, 0, 4)),
            "sr" => simple(st(9, 1, 8)),
            _ => table(&ADDI, 1),
        },
        "cmpi" => table(&CMPI, 1),
        "addq" | "subq" => table(&ADDQ, 1),
        "tst" => table(&ADD, 0),
        "clr" => table(&CLR, 0),
        "neg" | "negx" | "not" => table(&NEG, 0),
        "nbcd" => table(&NBCD, 0),
        "tas" => table(&TAS, 0),
        _ if is_scc(i.m) => table(&SCC, 0),
        "ext" if long => simple(st(1, 0, 1)),
        "ext" | "swap" => simple(st(1, 0, 2)),
        "extb" => simple(st(1, 0, 1)),
        "exg" => simple(
            if i.mode(0)? == Mode::Simple(Ea::An) && i.mode(1)? == Mode::Simple(Ea::An) {
                st(2, 1, 1)
            } else {
                st(1, 0, 1)
            },
        ),
        "mulu" => table(if long { &MULU_L } else { &MULU_W }, 0),
        "muls" => table(if long { &MULS_L } else { &MULS_W }, 0),
        "divu" | "divs" => table(if long { &DIV_L } else { &DIV_W }, 0),
        "divul" | "divsl" => table(&DIV_L, 0),
        "asl" | "asr" | "lsl" | "lsr" | "rol" | "ror" | "roxl" | "roxr" => {
            let (by_count, by_reg) = match i.m {
                "asl" => (&ASL_IMM, &ASL_REG),
                "rol" | "ror" => (&ROL_IMM, &ROL_REG),
                "roxl" | "roxr" => (&ROXL_IMM, &ROXL_REG),
                _ => (&ASR_IMM, &ASR_REG),
            };
            if i.ops.len() == 1 {
                return table(by_count, 0);
            }
            let dynamic = i.mode(0)? == Mode::Simple(Ea::Dn);
            table(if dynamic { by_reg } else { by_count }, 1)
        }
        "btst" | "bchg" | "bclr" | "bset" => {
            let dynamic = i.mode(0)? == Mode::Simple(Ea::Dn);
            table(
                match (i.m, dynamic) {
                    ("btst", false) => &BTST_IMM,
                    ("btst", true) => &BTST_REG,
                    (_, false) => &BCHG_IMM,
                    (_, true) => &BCHG_REG,
                },
                1,
            )
        }
        "bftst" | "bfchg" | "bfclr" | "bfset" | "bfextu" | "bfexts" | "bfffo" | "bfins" => {
            let op = usize::from(i.m == "bfins");
            let field = i.op(op).split_once('{')?.1;
            let dynamic = field.contains('d');
            // Clocks to add when the field crosses a long word boundary.
            let (imm, reg, (calc, execute)) = match i.m {
                "bftst" => (&BFTST_IMM, &BFTST_REG, (0, 0)),
                "bfextu" | "bfexts" => (&BFEXT_IMM, &BFEXT_REG, (0, 2)),
                "bfffo" => (&BFFFO_IMM, &BFFFO_REG, (0, 2)),
                "bfins" => (&BFINS_IMM, &BFINS_REG, (7, 7)),
                _ => (&BFCHG_IMM, &BFCHG_REG, (10, 9)),
            };
            let mode = i.field_mode(op)?;
            let stages = look(if dynamic { reg } else { imm }, mode)?;
            let wide = stages.plus(calc, execute);
            if mode.is_reg() {
                return simple(stages);
            }
            if let Some(spans) = i.field_spans_five(op) {
                return simple(if spans { wide } else { stages });
            }
            Some(Timing::either(
                stages.cost(),
                "within a long word",
                wide.cost(),
                "across two",
            ))
        }
        "chk" => table(&CHK, 0),
        "chk2" => {
            // One clock more for an address register.
            let more = u32::from(i.mode(1)? == Mode::Simple(Ea::An));
            simple(look(&CHK2, i.mode(0)?)?.plus(more, more))
        }
        "cmp2" => table(&CMP2, 0),
        "cas" => table(&CAS, 2),
        "cas2" => Some(Timing::either(56, "if equal", 51, "if not")),
        "jmp" => table(&JMP, 0),
        "jsr" => table(&JSR, 0),
        "lea" => table(&LEA, 0),
        "pea" => table(&PEA, 0),
        "bra" => simple(st(2, 0, 2)),
        "bsr" => simple(st(2, 1, 1)),
        _ if is_bcc(i.m) => Some(Timing::either(2, "taken", 3, "not taken")),
        _ if is_dbcc(i.m) => Some(Timing::either(3, "looping", 4, "when it falls through")),
        "movem" => movem(i),
        "movep" => match (i.mode(0)? == Mode::Simple(Ea::Dn), long) {
            (true, false) => simple(st(11, 2, 9)),
            (true, true) => simple(st(13, 2, 11)),
            (false, false) => simple(st(4, 2, 5)),
            (false, true) => simple(st(8, 2, 8)),
        },
        "moves" => match (i.mode(0)?, i.mode(1)?) {
            (src, _) if src.is_reg() => table(&MOVES_TO, 1),
            (_, Mode::Simple(Ea::An)) => table(&MOVES_AN, 0),
            _ => table(&MOVES_DN, 0),
        },
        "movec" => match i.mode(0) {
            Some(src) if src.is_reg() => simple(st(7, 1, 6)),
            _ => simple(st(11, 1, 10)),
        },
        "move16" => match (i.mode(0)?, i.mode(1)?) {
            (Mode::Simple(Ea::PostInc), Mode::Simple(Ea::PostInc)) => simple(st(6, 1, 7)),
            (Mode::Simple(Ea::AbsL), Mode::Simple(Ea::PostInc)) => simple(st(5, 0, 8)),
            _ => simple(st(4, 0, 7)),
        },
        "abcd" | "sbcd" => memory_pair(st(1, 0, 3), st(3, 1, 3)),
        "addx" | "subx" => memory_pair(st(1, 0, 1), st(3, 1, 2)),
        "cmpm" => simple(st(3, 1, 2)),
        "pack" => memory_pair(st(1, 0, 3), st(3, 2, 3)),
        "unpk" => memory_pair(st(1, 0, 4), st(3, 2, 4)),
        "link" => simple(st(3, 2, 1)),
        "unlk" => simple(st(2, 1, 1)),
        "nop" => simple(st(8, 1, 7)),
        "rts" => simple(st(5, 0, 5)),
        "rtd" => simple(st(6, 1, 5)),
        "rtr" => simple(st(7, 1, 6)),
        "rte" => simple(st(2, 0, 13)),
        "trap" | "illegal" => simple(st(16, 0, 16)),
        "trapv" => Some(Timing::either(5, "without trap", 19, "when it traps")),
        "trapf" => simple(st(1, 0, 1)),
        _ if i.m.strip_prefix("trap").is_some_and(super::is_condition) => {
            Some(Timing::either(5, "without trap", 19, "when it traps"))
        }
        "reset" => simple(st(521, 0, 521)),
        "pflush" | "pflusha" | "pflushn" => simple(st(11, 1, 10)),
        "pflushan" => simple(st(27, 1, 26)),
        "ptestr" | "ptestw" => simple(st(25, 11, 14)),
        "cinvl" | "cinva" => Some(Timing::at_least(9, "until the bus is idle")),
        "cinvp" => Some(Timing::at_least(266, "until the bus is idle")),
        "cpushl" => Some(Timing::at_least(6, "with dirty data to write back")),
        "cpushp" | "cpusha" => Some(Timing::at_least(267, "with dirty data to write back")),
        _ => fpu(i),
    }
}

/// MOVEM: the table entries are `base + D' + A'`, D' and A' being the number
/// of data registers (at least one) and address registers.
fn movem(i: &Insn) -> Option<Timing> {
    let (d, a, mem, to_regs) = match (register_kinds(i.op(0)), register_kinds(i.op(1))) {
        (Some((d, a)), None) => (d, a, i.mode(1)?, false),
        (None, Some((d, a))) => (d, a, i.mode(0)?, true),
        _ => return None,
    };
    let (row, pc) = row(mem);
    // (<ea> calculate, lead time) without the register count.
    let (calc, lead) = match (row, to_regs) {
        (3 | 6 | 10, false) | (4, true) | (0 | 1 | 8, _) => return None,
        (6, true) => (4, 2),
        (10, true) => (11, 3),
        (2..=7, to_regs) => (2 + u32::from(to_regs), 1),
        (9, to_regs) => (9 + u32::from(to_regs), 2),
        (11, to_regs) => (11 + u32::from(to_regs), 3),
        (12, to_regs) => (12 + u32::from(to_regs), 3),
        (13, to_regs) => (15 + u32::from(to_regs), 3),
        (14, to_regs) => (16 + u32::from(to_regs), 3),
        (15, to_regs) => (16 + u32::from(to_regs), 5),
        (_, to_regs) => (17 + u32::from(to_regs), 5),
    };
    let n = d.max(1) + a;
    let pc = u32::from(pc);
    let mut stages = st(calc + n + pc, lead + pc, calc - lead + n);
    if to_regs && !i.long() {
        // MOVEM.W sign extends every address register.
        stages = st(
            (stages.calc + a).saturating_sub(2 * u32::from(a > 0)),
            stages.lead,
            stages.base + a,
        );
    }
    Some(stages.timing())
}

/// Floating-point instructions (section 10.7). The figure is the longest
/// time one stage of the integer unit or the FPU is busy, i.e. the rate at
/// which independent instructions follow each other; the detail names the
/// latency until the result can be used. Only what the FPU executes in
/// hardware is listed.
fn fpu(i: &Insn) -> Option<Timing> {
    let m = i.m.strip_prefix('f')?;
    let fp = |op: usize| {
        i.op(op)
            .strip_prefix("fp")
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    let control = |op: usize| {
        i.op(op)
            .split('/')
            .all(|r| matches!(r, "fpcr" | "fpsr" | "fpiar"))
    };
    match m {
        "nop" => return Some(st(6, 0, 6).timing()),
        "save" => return Some(idle_or_null(look(&FSAVE, i.mode(0)?)?)),
        "restore" => return Some(idle_or_null(look(&FRESTORE, i.mode(0)?)?)),
        "move" | "movem" if control(0) || control(1) => {
            // Only the single register form is listed.
            let (list, ea) = if control(0) { (0, 1) } else { (1, 0) };
            if i.op(list).contains('/') {
                return None;
            }
            return Some(look(&FMOVE_CR, i.mode(ea)?)?.timing());
        }
        "movem" => {
            let (list, ea) = if i.op(0).starts_with("fp") {
                (0, 1)
            } else {
                (1, 0)
            };
            let stages = look(&FMOVEM, i.mode(ea)?)?;
            return Some(match super::fp_register_count(i.op(list)) {
                Some(n) => {
                    let more = 3 * n.saturating_sub(1);
                    stages.plus(more, more).timing()
                }
                None => {
                    // Dynamic list: one clock more, one to eight registers.
                    let (one, eight) = (stages.plus(1, 1), stages.plus(22, 22));
                    Timing::range(
                        one.cost(),
                        eight.cost(),
                        format!("{}-{}", one.cost(), eight.cost()),
                        format!("{}+3n cycles, n = registers in the list", one.cost() - 3),
                    )
                }
            });
        }
        _ => {}
    }
    if is_fp_condition(m, "b") {
        return Some(Timing::either(7, "taken", 6, "not taken"));
    }
    if is_fp_condition(m, "db") {
        return Some(Timing::either(11, "looping", 9, "if true"));
    }
    if is_fp_condition(m, "s") {
        return Some(look(&FSCC, i.mode(0)?)?.timing());
    }
    if is_fp_condition(m, "trap") {
        // The trap itself has no listed time.
        let mut timing = st(6, 1, 5).timing();
        timing.detail.push_str(", without trap");
        return Some(timing);
    }

    // FMOVE to memory or a data register.
    if m == "move" && fp(0) && !fp(1) {
        let (table, busy, latency) = match i.size {
            "s" | "d" => (&FMOVE_SD_TO, 3, 3),
            "x" | "" => (&FMOVE_X_TO, 4, 4),
            "b" | "w" | "l" => (&FMOVE_INT_TO, 9, 9),
            _ => return None,
        };
        return Some(fpu_timing(look(table, i.mode(1)?)?, busy, latency));
    }

    // FSxxx and FDxxx round to single and double.
    let (op, rounded) = match m.strip_prefix(['s', 'd']) {
        Some(rest)
            if matches!(
                rest,
                "add" | "sub" | "mul" | "div" | "sqrt" | "move" | "abs" | "neg"
            ) =>
        {
            (rest, true)
        }
        _ => (m, false),
    };
    let from_reg = fp(0);
    let int_unit = if from_reg {
        st(2, 1, 2)
    } else {
        let table = match i.size {
            "b" | "w" => &FP_BW,
            "l" => &FP_L,
            "s" => &FP_S,
            "d" => &FP_D,
            "x" | "" => &FP_X,
            _ => return None,
        };
        look(table, i.mode(0)?)?
    };
    let extended = !from_reg && matches!(i.size, "x" | "");
    let integer = !from_reg && matches!(i.size, "b" | "w" | "l");
    let x = u32::from(extended);
    // (busy, latency) of the conversion/execution/normalization stages for
    // normalized operands.
    let (busy, latency) = match op {
        "add" | "sub" if !integer => (3 + x, 7 + x),
        "mul" if !integer => (5, 9 + x),
        "div" if !integer => (38, 42 + x),
        "sqrt" if !integer => (103, 107 + x),
        "cmp" if !integer => (3 + x, 6 + x),
        "move" | "abs" | "neg" => match (integer, from_reg, rounded) {
            (true, ..) => (11, 18),
            (_, true, false) => (2, 2),
            (_, true, true) => (5, 5),
            (_, false, false) => (3 + x, 3 + x),
            // A double needs another pass only when rounded to single.
            (_, false, true) if i.size == "d" && m.starts_with('s') => (5, 5),
            (_, false, true) => (3 + 3 * x, 3 + 3 * x),
        },
        // Only the integer unit's share is listed.
        "tst" => return Some(int_unit.timing()),
        _ => return None,
    };
    Some(fpu_timing(int_unit, busy, latency))
}

fn fpu_timing(int_unit: Stages, busy: u32, latency: u32) -> Timing {
    let mut timing = Timing::fixed(int_unit.cost().max(busy));
    timing.detail = format!(
        "{} (FPU result after {latency}; integer unit: {})",
        timing.detail,
        int_unit.describe()
    );
    timing
}

fn idle_or_null(stages: Stages) -> Timing {
    let mut timing = stages.timing();
    timing.detail.push_str(", idle or null frame");
    timing
}
