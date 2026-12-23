//! MC68020 and MC68030 instruction timing (section 8.2 of the MC68020 and
//! sections 11.6 and 11.7 of the MC68030 user's manual).
//!
//! Both manuals build an instruction's time from an effective address table
//! and an operation table, laid out alike, so one function covers both. The
//! reported figure is the cache case. The best and worst case of the 68020
//! (full overlap, nothing cached) and the no-cache case of the 68030 are in
//! the detail text.

use super::mode::{Full, Indirect, Insn, Mode, Width};
use super::{Ea, Timing, fpcp, is_bcc, is_dbcc, is_scc, register_count};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Model {
    Mc68020,
    Mc68030,
}

/// Best, cache and worst case. The 68030 has no best case; there it repeats
/// the cache case, and the worst is the no-cache case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Clocks {
    best: u32,
    cache: u32,
    worst: u32,
}

impl std::ops::Add for Clocks {
    type Output = Clocks;
    fn add(self, o: Clocks) -> Clocks {
        Clocks {
            best: self.best + o.best,
            cache: self.cache + o.cache,
            worst: self.worst + o.worst,
        }
    }
}

type C3 = (u8, u8, u8);
type C2 = (u8, u8);

/// Effective address rows: 8 simple modes (`Dn`/`An`, `(An)`, `(An)+`,
/// `-(An)`, `(d16,An)`, `(xxx).W`, `(xxx).L`, `(d8,An,Xn)`), then
/// `(d16,An,Xn)`, then base displacement null/word/long without indirection
/// and the same three with a null, word and long outer displacement each.
type Rows<T> = [T; 21];

#[rustfmt::skip]
const FEA_020: Rows<C3> = [
    (0, 0, 0), (3, 4, 4), (4, 4, 4), (3, 5, 5), (3, 5, 6), (3, 4, 6), (3, 4, 7), (4, 7, 8),
    (4, 7, 9),
    (4, 7, 9), (6, 9, 12), (10, 13, 16),
    (9, 12, 13), (11, 14, 16), (11, 14, 17),
    (11, 14, 16), (13, 16, 19), (13, 16, 20),
    (15, 18, 20), (17, 20, 22), (17, 20, 24),
];
#[rustfmt::skip]
const FIEA_W_020: Rows<C3> = [
    (0, 2, 3), (3, 4, 4), (4, 6, 7), (3, 5, 6), (3, 5, 7), (3, 5, 7), (3, 6, 10), (4, 9, 11),
    (4, 9, 12),
    (4, 9, 12), (6, 11, 15), (10, 15, 19),
    (9, 14, 16), (11, 16, 19), (11, 16, 20),
    // `([d16,B],I,d32)` is missing from the table; one clock above
    // `([d16,B],I,d16)` when not cached, as in the other tables.
    (11, 16, 19), (13, 18, 22), (13, 18, 23),
    (15, 20, 23), (17, 22, 25), (17, 22, 27),
];
#[rustfmt::skip]
const FIEA_L_020: Rows<C3> = [
    (1, 4, 5), (3, 4, 7), (5, 8, 9), (4, 7, 8), (4, 7, 10), (4, 7, 10), (4, 8, 12), (5, 11, 13),
    (5, 11, 15),
    (5, 11, 14), (7, 13, 17), (11, 17, 21),
    (10, 16, 18), (12, 18, 21), (12, 18, 22),
    (12, 18, 21), (14, 20, 24), (14, 20, 25),
    (16, 22, 25), (18, 24, 27), (18, 24, 29),
];
#[rustfmt::skip]
const CEA_020: Rows<C3> = [
    (0, 0, 0), (2, 2, 2), (2, 2, 2), (2, 2, 2), (2, 2, 3), (2, 2, 3), (1, 4, 5), (1, 4, 5),
    (3, 6, 7),
    (3, 6, 7), (5, 8, 10), (9, 12, 15),
    (8, 11, 12), (10, 13, 15), (10, 13, 16),
    (10, 13, 15), (12, 15, 18), (12, 15, 19),
    (14, 17, 19), (16, 19, 21), (16, 19, 24),
];
/// Extension word plus calculated address. `-(An)` is missing from the
/// table and taken as `(An)`, which is how the 68030's has it.
#[rustfmt::skip]
const CIEA_020: Rows<C3> = [
    (0, 2, 3), (0, 2, 3), (2, 4, 5), (0, 2, 3), (1, 4, 5), (1, 4, 5), (2, 4, 6), (0, 6, 8),
    (3, 8, 10),
    (3, 8, 10), (5, 10, 13), (9, 14, 18),
    (8, 13, 15), (10, 15, 18), (10, 15, 19),
    (10, 15, 18), (12, 17, 21), (12, 17, 22),
    (14, 19, 22), (16, 21, 24), (16, 21, 24),
];
#[rustfmt::skip]
const JEA_020: Rows<C3> = [
    (0, 0, 0), (0, 2, 2), (0, 0, 0), (0, 0, 0), (1, 4, 4), (0, 2, 2), (0, 2, 2), (3, 6, 6),
    (3, 6, 6),
    (3, 6, 6), (5, 8, 8), (9, 12, 12),
    (8, 11, 11), (10, 13, 14), (10, 13, 14),
    (10, 13, 14), (12, 15, 17), (12, 15, 17),
    (14, 17, 19), (16, 19, 21), (16, 19, 23),
];
/// MOVE to memory: time above the fetch of a memory source.
#[rustfmt::skip]
const MOVE_MEM_020: Rows<C3> = [
    (0, 2, 3), (3, 3, 5), (3, 3, 5), (3, 3, 5), (3, 3, 7), (3, 3, 7), (5, 5, 9), (5, 5, 7),
    (7, 7, 10),
    (6, 6, 8), (8, 8, 12), (12, 12, 17),
    (10, 10, 8), (12, 12, 15), (13, 13, 18),
    (12, 12, 15), (14, 14, 18), (15, 15, 21),
    (16, 16, 20), (18, 18, 23), (19, 19, 25),
];
/// MOVE of a register to memory. Immediate data adds its fetch.
#[rustfmt::skip]
const MOVE_REG_020: Rows<C3> = [
    (0, 2, 3), (3, 4, 5), (4, 4, 5), (3, 5, 6), (3, 5, 7), (3, 4, 7), (5, 6, 9), (4, 7, 9),
    (6, 9, 12),
    (5, 8, 10), (7, 10, 14), (11, 14, 19),
    (9, 12, 14), (11, 14, 17), (12, 15, 20),
    (11, 14, 17), (13, 16, 20), (14, 17, 23),
    (15, 18, 22), (17, 20, 25), (18, 21, 27),
];

/// The 68030's rows: those of the 68020, then `(d16,An)` in the full format
/// and `([d16,An])` with a null, word and long outer displacement.
type Rows30 = [C2; 25];

#[rustfmt::skip]
const FEA_030: Rows30 = [
    (0, 0), (3, 3), (3, 3), (4, 4), (4, 4), (4, 4), (4, 5), (6, 6),
    (6, 7),
    (6, 7), (8, 10), (12, 13),
    (10, 10), (12, 13), (12, 14),
    (12, 13), (14, 16), (14, 17),
    (16, 17), (18, 20), (18, 21),
    (6, 7), (10, 10), (12, 13), (12, 14),
];
#[rustfmt::skip]
const FIEA_W_030: Rows30 = [
    (2, 2), (3, 4), (5, 5), (4, 4), (4, 5), (6, 6), (6, 7), (8, 8),
    (8, 9),
    (8, 9), (10, 12), (14, 16),
    (12, 12), (14, 15), (14, 16),
    (14, 15), (16, 18), (16, 19),
    (18, 19), (20, 22), (20, 23),
    (8, 9), (12, 12), (14, 15), (14, 16),
];
#[rustfmt::skip]
const FIEA_L_030: Rows30 = [
    (4, 4), (4, 5), (7, 7), (4, 5), (6, 8), (8, 8), (8, 9), (10, 10),
    (10, 11),
    (10, 11), (12, 14), (16, 18),
    (14, 14), (16, 17), (16, 18),
    (16, 17), (18, 20), (18, 21),
    (20, 21), (22, 24), (22, 25),
    (10, 11), (14, 14), (16, 17), (16, 18),
];
#[rustfmt::skip]
const CEA_030: Rows30 = [
    (0, 0), (2, 2), (2, 2), (2, 2), (2, 2), (2, 2), (4, 4), (4, 4),
    (6, 6),
    (6, 6), (8, 9), (12, 12),
    (10, 10), (12, 13), (12, 13),
    (12, 13), (14, 16), (14, 16),
    (16, 17), (18, 20), (18, 20),
    (6, 6), (10, 10), (12, 13), (12, 13),
];
#[rustfmt::skip]
const CIEA_030: Rows30 = [
    (2, 2), (2, 2), (4, 4), (2, 2), (4, 4), (4, 4), (6, 6), (6, 6),
    (8, 8),
    (8, 8), (10, 11), (14, 15),
    (12, 12), (14, 15), (14, 15),
    (14, 15), (16, 18), (16, 18),
    (18, 19), (20, 22), (20, 22),
    (8, 8), (12, 12), (14, 15), (14, 16),
];
#[rustfmt::skip]
const JEA_030: Rows30 = [
    (0, 0), (2, 2), (0, 0), (0, 0), (4, 4), (2, 2), (2, 2), (6, 6),
    (6, 6),
    (6, 6), (8, 9), (12, 13),
    (10, 10), (12, 12), (12, 12),
    (12, 13), (14, 15), (14, 15),
    (16, 17), (18, 19), (18, 19),
    (6, 6), (10, 10), (12, 12), (12, 12),
];
/// MOVE to memory; a register source has its own first three entries.
#[rustfmt::skip]
const MOVE_030: Rows30 = [
    (2, 2), (4, 5), (4, 5), (4, 5), (4, 5), (4, 5), (6, 7), (6, 7),
    (8, 9),
    (8, 9), (10, 12), (14, 16),
    (10, 11), (12, 14), (14, 16),
    (12, 14), (14, 17), (16, 19),
    (16, 18), (18, 21), (20, 23),
    (8, 9), (10, 11), (12, 14), (14, 16),
];
/// Address modes of the MMU instructions (section 11.7.1).
#[rustfmt::skip]
const MMU_EA_030: Rows30 = [
    (0, 0), (4, 4), (0, 0), (0, 0), (4, 4), (4, 4), (6, 6), (4, 4),
    (8, 8),
    (8, 8), (10, 10), (16, 16),
    (12, 12), (12, 12), (14, 14),
    (14, 14), (14, 14), (16, 16),
    (20, 20), (20, 20), (22, 22),
    (8, 8), (12, 12), (12, 12), (14, 14),
];

/// Row of an addressing mode; immediate data has none.
fn row(mode: Mode, model: Model) -> Option<usize> {
    Some(match mode {
        Mode::Simple(ea) => match ea {
            Ea::Dn | Ea::An => 0,
            Ea::Ind => 1,
            Ea::PostInc => 2,
            Ea::PreDec => 3,
            Ea::Disp | Ea::PcDisp => 4,
            Ea::AbsW => 5,
            Ea::AbsL => 6,
            Ea::Index | Ea::PcIndex => 7,
            Ea::Imm => return None,
        },
        Mode::Full(f) => full_row(f, model),
    })
}

fn full_row(f: Full, model: Model) -> usize {
    // The 68030 has a faster path for a word displacement from An or the PC
    // that is not indexed before the indirection.
    let word_from_an = f.based && f.bd == Width::Word;
    match f.indirect {
        Indirect::None => match (word_from_an, f.index) {
            (true, true) => 8,
            (true, false) if model == Model::Mc68030 => 21,
            _ => 9 + f.bd as usize,
        },
        Indirect::Pre(od) if word_from_an && !f.index && model == Model::Mc68030 => {
            22 + od as usize
        }
        Indirect::Post(od) if word_from_an && model == Model::Mc68030 => 22 + od as usize,
        Indirect::Pre(od) | Indirect::Post(od) => 12 + 3 * f.bd as usize + od as usize,
    }
}

/// An effective address table of both models.
type Pair = (&'static Rows<C3>, &'static Rows30);

const FEA: Pair = (&FEA_020, &FEA_030);
const FIEA_W: Pair = (&FIEA_W_020, &FIEA_W_030);
const FIEA_L: Pair = (&FIEA_L_020, &FIEA_L_030);
const CEA: Pair = (&CEA_020, &CEA_030);
const CIEA: Pair = (&CIEA_020, &CIEA_030);
const JEA: Pair = (&JEA_020, &JEA_030);

struct Tables {
    model: Model,
}

impl Tables {
    fn is_030(&self) -> bool {
        self.model == Model::Mc68030
    }

    /// Clocks of an operation: 68020 best/cache/worst, 68030 cache/no cache.
    fn op(&self, c20: C3, c30: C2) -> Clocks {
        let (best, cache, worst) = match self.model {
            Model::Mc68020 => c20,
            Model::Mc68030 => (c30.0, c30.0, c30.1),
        };
        Clocks {
            best: best.into(),
            cache: cache.into(),
            worst: worst.into(),
        }
    }

    fn look(&self, table: Pair, mode: Mode) -> Option<Clocks> {
        let row = row(mode, self.model)?;
        Some(match self.model {
            Model::Mc68020 => self.op(table.0[row], (0, 0)),
            Model::Mc68030 => self.op((0, 0, 0), table.1[row]),
        })
    }

    /// Fetch effective address, immediate data included.
    fn fetch(&self, mode: Mode, long: bool) -> Option<Clocks> {
        match (mode, long) {
            (Mode::Simple(Ea::Imm), false) => Some(self.op((0, 2, 3), (2, 2))),
            (Mode::Simple(Ea::Imm), true) => Some(self.op((0, 4, 5), (4, 4))),
            _ => self.look(FEA, mode),
        }
    }

    /// Fetch of an extension word and of the operand `mode`.
    fn fetch_extended(&self, mode: Mode) -> Option<Clocks> {
        match mode {
            Mode::Simple(Ea::Imm) => Some(self.op((0, 6, 8), (6, 6))),
            _ => self.look(FIEA_W, mode),
        }
    }

    fn timing(&self, c: Clocks) -> Timing {
        let mut timing = Timing::fixed(c.cache);
        timing.detail = if self.is_030() {
            format!("{} cycles, {} without the cache", c.cache, c.worst)
        } else {
            format!(
                "{} cycles from the cache, {} at best, {} at worst",
                c.cache, c.best, c.worst
            )
        };
        timing
    }

    fn at_most(&self, c: Clocks) -> Timing {
        let mut timing = self.timing(c);
        timing.label = format!("≤{}", c.cache);
        timing.detail = format!("at most {}", timing.detail);
        timing
    }
}

pub(super) fn timing(i: &Insn, model: Model) -> Option<Timing> {
    let t = Tables { model };
    let long = i.long();
    let dn = Mode::Simple(Ea::Dn);
    let an = Mode::Simple(Ea::An);
    let imm = Mode::Simple(Ea::Imm);
    let plain = |c20, c30| Some(t.timing(t.op(c20, c30)));
    let sum = |a: Clocks, c20, c30| Some(t.timing(a + t.op(c20, c30)));
    let either = |a: Clocks, a_what: &str, b: Clocks, b_what: &str| {
        Some(Timing::either(a.cache, a_what, b.cache, b_what))
    };
    // Read-modify-write of a memory operand.
    let update = ((3, 4, 6), (3, 4));
    match i.m {
        "move" | "movea" => {
            match (i.op(0), i.op(1)) {
                (_, "ccr") => return sum(t.fetch(i.mode(0)?, false)?, (4, 4, 5), (4, 4)),
                (_, "sr") => return sum(t.fetch(i.mode(0)?, false)?, (8, 8, 11), (8, 10)),
                ("ccr" | "sr", _) => {
                    let dst = i.mode(1)?;
                    if dst == dn {
                        return plain((1, 4, 5), (4, 4));
                    }
                    return sum(t.look(CEA, dst)?, (5, 5, 7), (4, 5));
                }
                ("usp", _) | (_, "usp") => return plain((0, 2, 3), (4, 4)),
                _ => {}
            }
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            let fetch = t.fetch(src, long)?;
            if t.is_030() {
                return match (src.is_reg(), dst) {
                    (true, Mode::Simple(Ea::Ind | Ea::PostInc)) => plain((0, 0, 0), (3, 4)),
                    (true, Mode::Simple(Ea::PreDec)) => plain((0, 0, 0), (4, 4)),
                    _ => Some(t.timing(fetch + t.look((&FEA_020, &MOVE_030), dst)?)),
                };
            }
            if src == imm {
                // Fetching the data overlaps the address calculation of an
                // indexed destination, and the opword when not cached.
                let indexed = matches!(dst, Mode::Simple(Ea::Index) | Mode::Full(_));
                let data = match (long, indexed) {
                    (false, false) => (0, 2, 0),
                    (false, true) => (0, 0, 0),
                    (true, false) => (0, 4, 2),
                    (true, true) => (0, 2, 2),
                };
                let store = t.look((&MOVE_REG_020, &MOVE_030), dst)?;
                return sum(store, data, (0, 0));
            }
            let table = if src.is_reg() {
                &MOVE_REG_020
            } else {
                &MOVE_MEM_020
            };
            let mut fetch = fetch;
            if src == Mode::Simple(Ea::AbsW) {
                // One clock less than on its own when not cached.
                fetch.worst -= 1;
            }
            Some(t.timing(fetch + t.look((table, &MOVE_030), dst)?))
        }
        "moveq" => plain((0, 2, 3), (2, 2)),
        "add" | "sub" | "and" | "or" | "eor" | "cmp" | "adda" | "suba" | "cmpa" => {
            let (src, dst) = (i.mode(0)?, i.mode(1)?);
            if src == imm && !dst.is_reg() {
                return immediate(&t, i, dst);
            }
            if !dst.is_reg() {
                return sum(t.look(FEA, dst)?, update.0, update.1);
            }
            let fetch = t.fetch(src, long)?;
            match (i.m.trim_end_matches('a'), dst == an) {
                ("cmp", true) => sum(fetch, (1, 4, 4), (4, 4)),
                (_, true) if !long => sum(fetch, (0, 2, 3), (4, 4)),
                _ => sum(fetch, (0, 2, 3), (2, 2)),
            }
        }
        "addi" | "subi" | "andi" | "ori" | "eori" | "cmpi" => {
            if matches!(i.op(1), "sr" | "ccr") {
                return plain((9, 12, 15), (12, 14));
            }
            immediate(&t, i, i.mode(1)?)
        }
        "addq" | "subq" => match i.mode(1)? {
            dst if dst.is_reg() => plain((0, 2, 3), (2, 2)),
            dst => sum(t.look(FEA, dst)?, update.0, update.1),
        },
        "mulu" | "muls" if long => {
            let fetch = t.fetch_extended(i.mode(0)?)?;
            Some(t.at_most(fetch + t.op((41, 43, 44), (44, 44))))
        }
        "mulu" | "muls" => {
            let fetch = t.fetch(i.mode(0)?, false)?;
            Some(t.at_most(fetch + t.op((25, 27, 28), (28, 28))))
        }
        "divu" | "divs" | "divul" | "divsl" => {
            let signed = i.m.starts_with("divs");
            let (fetch, op) = if long || i.m.ends_with('l') {
                (
                    t.fetch_extended(i.mode(0)?)?,
                    if signed {
                        t.op((88, 90, 91), (90, 90))
                    } else {
                        t.op((76, 78, 79), (78, 78))
                    },
                )
            } else {
                (
                    t.fetch(i.mode(0)?, false)?,
                    if signed {
                        t.op((54, 56, 57), (56, 56))
                    } else {
                        t.op((42, 44, 44), (44, 44))
                    },
                )
            };
            Some(t.at_most(fetch + op))
        }
        "chk" => sum(t.fetch(i.mode(0)?, long)?, (8, 8, 8), (8, 8)),
        "chk2" => sum(t.fetch_extended(i.mode(0)?)?, (16, 18, 18), (18, 18)),
        "cmp2" => Some(t.at_most(t.fetch_extended(i.mode(0)?)? + t.op((16, 18, 18), (20, 20)))),

        "clr" => match i.mode(0)? {
            m if m == dn => plain((0, 2, 3), (2, 2)),
            mem => sum(t.look(CEA, mem)?, update.0, update.1),
        },
        "neg" | "negx" | "not" => match i.mode(0)? {
            m if m == dn => plain((0, 2, 3), (2, 2)),
            mem => sum(t.look(FEA, mem)?, update.0, update.1),
        },
        "tst" => sum(t.fetch(i.mode(0)?, long)?, (0, 2, 3), (2, 2)),
        "ext" | "extb" => plain((1, 4, 4), (4, 4)),
        "swap" => plain((1, 4, 4), (4, 4)),
        "exg" => plain((0, 2, 3), (4, 4)),
        // Neither manual lists NBCD on memory.
        "nbcd" if i.mode(0)? == dn => plain((6, 6, 6), (6, 6)),
        "tas" => match i.mode(0)? {
            m if m == dn => plain((1, 4, 4), (4, 4)),
            mem => sum(t.look(CEA, mem)?, (12, 12, 13), (12, 12)),
        },
        _ if is_scc(i.m) => match i.mode(0)? {
            m if m == dn => plain((1, 4, 4), (4, 4)),
            mem => sum(t.look(CEA, mem)?, (6, 6, 6), (5, 5)),
        },
        "asl" | "asr" | "lsl" | "lsr" | "rol" | "ror" | "roxl" | "roxr" => shift(&t, i),
        "btst" | "bchg" | "bclr" | "bset" => {
            let test = i.m == "btst";
            let (bit, dst) = (i.mode(0)?, i.mode(1)?);
            let c30 = if test { (4, 4) } else { (6, 6) };
            if dst == dn {
                return plain((1, 4, 5), c30);
            }
            let ea = match (dst, bit == imm) {
                (m, _) if m == imm => t.fetch(m, false)?,
                (m, true) => t.look(FIEA_W, m)?,
                (m, false) => t.look(FEA, m)?,
            };
            sum(ea, (4, 4, 5), c30)
        }
        "bftst" | "bfchg" | "bfclr" | "bfset" | "bfextu" | "bfexts" | "bfffo" | "bfins" => {
            let op = usize::from(i.m == "bfins");
            // Register, up to four bytes, five bytes.
            let (reg, four, five) = match i.m {
                "bftst" => (
                    t.op((3, 6, 7), (8, 8)),
                    t.op((11, 11, 12), (10, 10)),
                    t.op((15, 15, 16), (14, 14)),
                ),
                "bfextu" | "bfexts" => (
                    t.op((5, 8, 8), (10, 10)),
                    t.op((13, 13, 13), (12, 12)),
                    t.op((18, 18, 18), (18, 18)),
                ),
                "bfins" => (
                    t.op((7, 10, 10), (12, 12)),
                    t.op((14, 14, 15), (12, 12)),
                    t.op((20, 20, 21), (18, 18)),
                ),
                "bfffo" => (
                    t.op((15, 18, 18), (20, 20)),
                    t.op((24, 24, 24), (22, 22)),
                    t.op((32, 32, 32), (28, 28)),
                ),
                _ => (
                    t.op((9, 12, 12), (14, 14)),
                    t.op((16, 16, 16), (14, 14)),
                    t.op((24, 24, 24), (22, 22)),
                ),
            };
            let mode = i.field_mode(op)?;
            if mode == dn {
                return Some(t.timing(reg));
            }
            let ea = t.look(CIEA, mode)?;
            if let Some(wide) = i.field_spans_five(op) {
                return Some(t.timing(ea + if wide { five } else { four }));
            }
            either(ea + four, "within four bytes", ea + five, "across five")
        }

        "bra" => plain((3, 6, 9), (6, 8)),
        "bsr" => plain((5, 7, 13), (6, 9)),
        _ if is_bcc(i.m) => {
            let not = match i.size {
                "w" => t.op((3, 6, 7), (6, 6)),
                "l" => t.op((3, 6, 9), (6, 8)),
                _ => t.op((1, 4, 5), (4, 4)),
            };
            either(t.op((3, 6, 9), (6, 8)), "taken", not, "not taken")
        }
        _ if is_dbcc(i.m) => either(
            t.op((3, 6, 9), (6, 8)),
            "looping or if true",
            t.op((7, 10, 10), (10, 13)),
            "when the count expires",
        ),
        "jmp" => sum(t.look(JEA, i.mode(0)?)?, (1, 4, 7), (4, 6)),
        "jsr" => sum(t.look(JEA, i.mode(0)?)?, (3, 5, 11), (4, 7)),
        "lea" => sum(t.look(CEA, i.mode(0)?)?, (2, 2, 3), (2, 2)),
        "pea" => sum(t.look(CEA, i.mode(0)?)?, (3, 5, 6), (4, 4)),
        "rts" => plain((9, 10, 12), (9, 11)),
        "rtd" => plain((9, 10, 12), (10, 12)),
        "rtr" => plain((13, 14, 15), (12, 14)),
        "rte" => plain((20, 21, 24), (18, 20)),

        "movem" => {
            let (n, mem, load) = match (register_count(i.op(0)), register_count(i.op(1))) {
                (Some(n), None) => (n, i.mode(1)?, false),
                (None, Some(n)) => (n, i.mode(0)?, true),
                _ => return None,
            };
            let ea = t.look(CIEA, mem)?;
            // The 68030 manual prints its two formulas for the opposite
            // directions; its own example in section 11.4 has them so.
            let (base, per) = match (load, t.is_030()) {
                (true, _) => (t.op((8, 8, 9), (8, 8)), 4),
                (false, false) => (t.op((4, 4, 5), (0, 0)), 3),
                (false, true) => (t.op((0, 0, 0), (4, 4)), 2),
            };
            let transfer = Clocks {
                best: per * n,
                cache: per * n,
                worst: per * n,
            };
            Some(t.timing(ea + base + transfer))
        }
        "movep" => match (i.mode(0)? == dn, long) {
            (true, false) => plain((8, 11, 11), (10, 10)),
            (true, true) => plain((14, 17, 17), (14, 14)),
            (false, false) => plain((10, 12, 12), (10, 10)),
            (false, true) => plain((16, 18, 18), (14, 14)),
        },
        "moves" => match (i.mode(0)?, i.mode(1)?) {
            (src, mem) if src.is_reg() => sum(t.look(CIEA, mem)?, (5, 5, 7), (5, 6)),
            (mem, _) => sum(t.look(CIEA, mem)?, (7, 7, 8), (7, 7)),
        },
        "movec" => {
            if !i.mode(0).is_some_and(Mode::is_reg) {
                return plain((3, 6, 7), (6, 6));
            }
            // The 68030 writes SFC, DFC and CACR more slowly.
            let slow = matches!(i.op(1), "sfc" | "dfc" | "cacr");
            plain((9, 12, 13), if slow { (12, 12) } else { (6, 6) })
        }

        "abcd" | "sbcd" if i.mode(0)? == dn => plain((4, 4, 5), (4, 4)),
        "abcd" | "sbcd" => plain((14, 16, 17), (13, 14)),
        "addx" | "subx" if i.mode(0)? == dn => plain((2, 2, 3), (2, 2)),
        "addx" | "subx" => plain((10, 12, 13), (9, 10)),
        "cmpm" => plain((8, 9, 10), (8, 8)),
        "pack" if i.mode(0)? == dn => plain((3, 6, 7), (6, 6)),
        "unpk" if i.mode(0)? == dn => plain((5, 8, 9), (8, 8)),
        "pack" | "unpk" => plain((11, 13, 13), (11, 11)),

        "cas" => {
            let ea = t.look(CIEA, i.mode(2)?)?;
            either(
                ea + t.op((15, 15, 16), (13, 13)),
                "if equal",
                ea + t.op((12, 12, 13), (11, 11)),
                "if not",
            )
        }
        "cas2" => either(
            t.op((23, 25, 28), (24, 26)),
            "if equal",
            t.op((19, 22, 25), (24, 24)),
            "if not",
        ),
        "callm" if !t.is_030() => {
            let ea = t.look(FIEA_W, i.mode(1)?)?;
            either(
                ea + t.op((28, 30, 36), (0, 0)),
                "for module type 0",
                ea + t.op((48, 50, 56), (0, 0)),
                "for type 1 without a stack copy",
            )
        }
        "rtm" if !t.is_030() => either(
            t.op((18, 19, 22), (0, 0)),
            "for module type 0",
            t.op((31, 32, 35), (0, 0)),
            "for type 1",
        ),

        "link" if long => plain((4, 6, 10), (6, 7)),
        "link" => plain((3, 5, 7), (4, 5)),
        "unlk" => plain((5, 6, 7), (5, 5)),
        "nop" => plain((2, 2, 3), (2, 2)),
        "bkpt" => plain((9, 10, 10), (9, 9)),
        "stop" => plain((8, 8, 8), (8, 8)),
        "reset" => Some(Timing::fixed(518)),
        "trap" | "illegal" => plain((20, 20, 27), (18, 20)),
        "trapv" => either(
            t.op((1, 4, 5), (4, 4)),
            "without trap",
            t.op((23, 25, 32), (22, 24)),
            "when it traps",
        ),
        _ if i.m.strip_prefix("trap").is_some_and(super::is_condition) => {
            let (no, yes) = match i.size {
                "w" => (t.op((3, 6, 7), (6, 6)), t.op((23, 25, 33), (24, 26))),
                "l" => (t.op((5, 8, 10), (8, 8)), t.op((23, 25, 33), (26, 28))),
                _ => (t.op((1, 4, 5), (4, 4)), t.op((23, 25, 32), (22, 24))),
            };
            either(no, "without trap", yes, "when it traps")
        }
        _ if i.m.starts_with('f') => fpcp::timing(i),
        // A 68851's own times are not in the 68020 manual.
        _ if t.is_030() => mmu(&t, i),
        _ => None,
    }
}

fn immediate(t: &Tables, i: &Insn, dst: Mode) -> Option<Timing> {
    let table = if i.long() { FIEA_L } else { FIEA_W };
    let fetch = t.look(table, dst)?;
    let compare = i.m.starts_with("cmp");
    let op = if compare || dst.is_reg() {
        t.op((0, 2, 3), (2, 2))
    } else {
        t.op((3, 4, 6), (3, 4))
    };
    Some(t.timing(fetch + op))
}

fn shift(t: &Tables, i: &Insn) -> Option<Timing> {
    let kind = &i.m[..i.m.len() - 1];
    let target = i.mode(i.ops.len().checked_sub(1)?)?;
    if target != Mode::Simple(Ea::Dn) {
        let op = match (i.m, kind) {
            ("asl", _) => t.op((6, 6, 7), (6, 6)),
            (_, "ro") => t.op((7, 7, 7), (6, 6)),
            _ => t.op((5, 5, 6), (4, 4)),
        };
        return Some(t.timing(t.look(FEA, target)? + op));
    }
    let dynamic = i.ops.len() == 2 && i.mode(0)? == Mode::Simple(Ea::Dn);
    let c = match (i.m, kind, dynamic) {
        (_, "ls", false) => t.op((1, 4, 4), (4, 4)),
        (_, "ls", true) => t.op((3, 6, 6), (6, 6)),
        ("asl", _, false) => t.op((5, 8, 8), (6, 6)),
        ("asl", _, true) => t.op((5, 8, 8), (8, 8)),
        ("asr", _, false) => t.op((3, 6, 6), (4, 4)),
        ("asr", _, true) => t.op((3, 6, 6), (6, 6)),
        (_, "ro", false) => t.op((5, 8, 8), (6, 6)),
        (_, "ro", true) => t.op((5, 8, 8), (8, 8)),
        _ => t.op((9, 12, 12), (12, 12)),
    };
    // On the 68030 a count beyond the operand's size takes longer.
    let beyond = match (i.m, kind) {
        ("asr", _) => 10,
        (_, "ls") => 8,
        _ => c.cache,
    };
    if t.is_030() && dynamic && beyond > c.cache {
        return Some(Timing::either(
            c.cache,
            "for a count up to the operand size",
            beyond,
            "above it",
        ));
    }
    Some(t.timing(c))
}

/// The 68030's MMU instructions (section 11.7).
fn mmu(t: &Tables, i: &Insn) -> Option<Timing> {
    let ea = |op: usize| t.look((&FEA_020, &MMU_EA_030), i.mode(op)?);
    // A function code held in SFC or DFC takes four clocks more.
    let fc = if matches!(i.op(0), "sfc" | "dfc") {
        4
    } else {
        0
    };
    let sum = |a: Clocks, c30| Some(t.timing(a + t.op((0, 0, 0), c30)));
    let none = t.op((0, 0, 0), (0, 0));
    match i.m {
        "pmove" | "pmovefd" => {
            let reg = |op: usize| {
                matches!(
                    i.op(op),
                    "tc" | "srp" | "crp" | "tt0" | "tt1" | "mmusr" | "psr"
                )
            };
            match (reg(0), reg(1)) {
                (true, _) => match i.op(0) {
                    "tt0" | "tt1" => sum(ea(1)?, (8, 8)),
                    _ => sum(ea(1)?, (4, 5)),
                },
                (_, true) => match i.op(1) {
                    "mmusr" | "psr" => sum(ea(0)?, (6, 6)),
                    "tc" => {
                        let ea = ea(0)?.cache;
                        Some(Timing::either(
                            14 + ea,
                            "with translation disabled",
                            38 + ea,
                            "enabled",
                        ))
                    }
                    _ => sum(ea(0)?, (12, 14)),
                },
                _ => None,
            }
        }
        "pflusha" => sum(none, (12, 14)),
        "pflush" => {
            let ea = if i.ops.len() > 2 { ea(2)? } else { none };
            sum(ea, (16 + fc, 18 + fc))
        }
        "ploadr" | "ploadw" => {
            let c = ea(1)? + t.op((0, 0, 0), (8 + fc, 10 + fc));
            Some(Timing::at_least(c.cache, "for the table search"))
        }
        "ptestr" | "ptestw" => {
            let ea = ea(1)?;
            if i.op(2) == "#0" {
                return sum(ea, (22, 22));
            }
            Some(t.at_most(ea + t.op((0, 0, 0), (88, 88))))
        }
        _ => None,
    }
}
