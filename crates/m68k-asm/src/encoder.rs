//! Instruction encoder dispatcher - routes mnemonic + operands to encoder functions.

use m68k_core::errors::AsmError;
use m68k_core::opcodes::{PmmuCond, pmmu_conditional};
use m68k_core::operands::Operand;

use crate::enc_bitfield::enc_bitfield;
use crate::enc_flow::*;
use crate::enc_fpu::*;
use crate::enc_logic::*;
use crate::enc_math::*;
use crate::enc_mmu::*;
use crate::enc_move::*;

/// Whether an operand names a given special register (`CCR`, `SR`, `USP`).
///
/// These are `Operand::Special`, not marker immediates: encoding them as
/// `Immediate(-1)`/`(-2)`/`(0x800)` made those literal values collide with
/// the markers, so `MOVE.W #-1,D0` assembled as `MOVE CCR,D0`.
fn is_special(op: &Operand, name: &str) -> bool {
    matches!(op, Operand::Special(n) if n.eq_ignore_ascii_case(name))
}

/// FPU arithmetic-instruction opclass/opmode field (extension word bits 6-0).
///
/// Delegates to the shared table in `m68k-core`; the assembler and the
/// disassembler previously kept separate copies that had drifted from the
/// hardware in the same six places, so they agreed with each other and
/// nothing failed.
fn fpu_arith_cmd(mnemonic: &str) -> Option<u16> {
    // FMOVE has its own dispatch path (register/control-register forms and
    // the k-factor syntax), so it is deliberately not reachable here.
    if mnemonic.eq_ignore_ascii_case("fmove") {
        return None;
    }
    m68k_core::opcodes::fpu_arith_code(mnemonic)
}

/// "Short" (rounding-precision-forcing) FPU instruction opclass/opmode field, by mnemonic.
fn fpu_short_cmd(mnemonic: &str) -> Option<u16> {
    m68k_core::opcodes::fpu_short_code(mnemonic)
}

/// Extract a branch target address from any operand variant
/// `parse_operand_text` can produce for a plain numeric-or-label operand.
/// FBcc/FDBcc previously matched only `Operand::Address`, but a label that
/// resolves during parsing (rather than falling through to the
/// forward-reference placeholder) comes back as `AbsoluteShort`/
/// `AbsoluteLong`/`Memory` instead — the same set `encode_branch`/
/// `encode_dbcc_branch` in assembler.rs already handle for plain
/// Bcc/DBcc. Without this, `FBEQ label`/`FDBEQ D0,label` failed with
/// "requires an address operand" for any already-resolvable label.
fn branch_target_address(op: &Operand) -> Option<i64> {
    match op {
        Operand::Address(t) => Some(*t),
        Operand::Immediate(t) => Some(*t),
        Operand::Memory(t) => Some(*t),
        Operand::AbsoluteShort(t) => Some(*t as i64),
        Operand::AbsoluteLong(t) => Some(*t as i64),
        _ => None,
    }
}

/// Cache-scope operand for the 68040 cache instructions (CINVA/CPUSHA and
/// the line/page variants): accepts either a plain immediate (`#2`) or one
/// of the conventional scope names NC/DC/IC/BC (0/1/2/3), which is how
/// the Motorola manuals write them.
///
/// The names can't be handled in the generic operand parser: `DC` is also
/// the define-constant directive and all four are valid label names, so
/// they're only unambiguous once the mnemonic is known. A name reaching
/// here has been parsed as a symbol reference (`Operand::Address`, the
/// forward-reference placeholder) or `Operand::Special`, depending on
/// whether it happened to resolve — both are treated as a scope name.
fn cache_scope(op: Option<&Operand>) -> Option<i64> {
    match op? {
        Operand::Immediate(v) => Some(*v),
        Operand::Special(name) => cache_scope_by_name(name),
        _ => None,
    }
}

fn cache_scope_by_name(name: &str) -> Option<i64> {
    match name.to_uppercase().as_str() {
        "NC" => Some(0),
        "DC" => Some(1),
        "IC" => Some(2),
        "BC" => Some(3),
        _ => None,
    }
}

/// FPU condition-code value (0-31), by condition mnemonic suffix (e.g. "EQ", "OGT", "F").
pub(crate) fn fpu_cc(cond: &str) -> Option<u16> {
    Some(match cond {
        "F" => 0x00,
        "EQ" => 0x01,
        "OGT" => 0x02,
        "OGE" => 0x03,
        "OLT" => 0x04,
        "OLE" => 0x05,
        "OGL" => 0x06,
        "OR" => 0x07,
        "UN" => 0x08,
        "UEQ" => 0x09,
        "UGT" => 0x0A,
        "UGE" => 0x0B,
        "ULT" => 0x0C,
        "ULE" => 0x0D,
        "NE" => 0x0E,
        "T" => 0x0F,
        "SF" => 0x10,
        "SEQ" => 0x11,
        "GT" => 0x12,
        "GE" => 0x13,
        "LT" => 0x14,
        "LE" => 0x15,
        "GL" => 0x16,
        "GLE" => 0x17,
        "NGLE" => 0x18,
        "NGL" => 0x19,
        "NLE" => 0x1A,
        "NLT" => 0x1B,
        "NGE" => 0x1C,
        "NGT" => 0x1D,
        "SNE" => 0x1E,
        "ST" => 0x1F,
        _ => return None,
    })
}

/// `value` as an immediate of the given size: a 32-bit spelling of a small
/// negative number (`#$FFFFFFFE` with `.w`) is that number.
pub(crate) fn sign_extended(value: i64, mnemonic: &str, size: Option<&str>) -> i64 {
    let bits = match size.map(str::to_ascii_lowercase).as_deref() {
        Some("b") => 7,
        Some("w") => 15,
        // Without a size nearly everything is `.w`; these are not.
        None if !mnemonic.eq_ignore_ascii_case("moveq")
            && !mnemonic.to_ascii_lowercase().starts_with(['f', 'b']) =>
        {
            15
        }
        _ => return value,
    };
    let wrapped = value - (1 << 32);
    if (-(1i64 << bits)..0).contains(&wrapped) {
        wrapped
    } else {
        value
    }
}

/// A 16-bit immediate field (signed or unsigned spelling). Casting with
/// `as u16` silently kept the low half of `#$10000`.
fn imm_word(v: i64, what: &str) -> Result<u16, AsmError> {
    if (-0x8000..=0xFFFF).contains(&v) {
        Ok(v as u16)
    } else {
        Err(AsmError::new(format!(
            "{what} immediate {v} does not fit 16 bits"
        )))
    }
}

/// An 8-bit immediate (the CCR forms), in the low byte of its word.
fn imm_byte(v: i64, what: &str) -> Result<u16, AsmError> {
    if (-0x80..=0xFF).contains(&v) {
        Ok(v as u16 & 0xFF)
    } else {
        Err(AsmError::new(format!(
            "{what} immediate {v} does not fit 8 bits"
        )))
    }
}

/// Encode a single instruction given mnemonic, size, operands, current PC, and CPU.
///
/// The caller checks first that the target has the instruction at all
/// ([`m68k_core::cpu_gate::check_mnemonic_cpu`]); `cpu` decides here which
/// of its forms and addressing modes exist.
pub fn encode_instruction(
    mnemonic: &str,
    size: Option<&str>,
    src: Option<&Operand>,
    dst: Option<&Operand>,
    pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    match mnemonic {
        // No-operand instructions
        "NOP" => enc_nop(),
        "RTS" => enc_rts(),
        "RTE" => enc_rte(),
        "RTR" => enc_rtr(),
        "TRAPV" => enc_trapv(),
        "RESET" => enc_reset(),
        "STOP" => {
            if let Some(Operand::Immediate(v)) = src {
                enc_stop(imm_word(*v, "STOP")?)
            } else {
                Err(AsmError::new("STOP requires immediate operand"))
            }
        }
        "ILLEGAL" => enc_illegal(),

        // Branch instructions
        "BRA" => {
            if let Some(Operand::Address(t)) = dst {
                enc_bra(*t as i32, pc + 2, cpu)
            } else {
                Err(AsmError::new("BRA requires address operand"))
            }
        }
        "BSR" => {
            if let Some(Operand::Address(t)) = dst {
                enc_bsr(*t as i32, pc + 2)
            } else {
                Err(AsmError::new("BSR requires address operand"))
            }
        }
        "Bcc" | "BHI" | "BLS" | "BCC" | "BCS" | "BHS" | "BLO" | "BNE" | "BEQ" | "BVC" | "BVS"
        | "BPL" | "BMI" | "BGE" | "BLT" | "BGT" | "BLE" => {
            if let Some(Operand::Address(t)) = dst {
                let cond = match mnemonic {
                    "Bcc" => "cc",
                    "BHI" => "hi",
                    "BLS" => "ls",
                    "BCC" => "cc",
                    "BCS" => "cs",
                    // `HS`/`LO` are the unsigned spellings of `CC`/`CS`;
                    // see COND_CODES in enc_flow.rs.
                    "BHS" => "cc",
                    "BLO" => "cs",
                    "BNE" => "ne",
                    "BEQ" => "eq",
                    "BVC" => "vc",
                    "BVS" => "vs",
                    "BPL" => "pl",
                    "BMI" => "mi",
                    "BGE" => "ge",
                    "BLT" => "lt",
                    "BGT" => "gt",
                    "BLE" => "le",
                    _ => {
                        return Err(AsmError::new(format!(
                            "unknown branch condition: {}",
                            mnemonic
                        )));
                    }
                };
                enc_bcc(cond, *t as i32, pc + 2, cpu)
            } else {
                Err(AsmError::new("Bcc requires address operand"))
            }
        }

        // DBcc instructions
        "DBcc" | "DBT" | "DBF" | "DBHI" | "DBLS" | "DBCC" | "DBCS" | "DBHS" | "DBLO" | "DBNE"
        | "DBEQ" | "DBVC" | "DBVS" | "DBPL" | "DBMI" | "DBGE" | "DBLT" | "DBGT" | "DBLE"
        | "DBRA" => {
            if let (Some(Operand::DataReg(rn)), Some(Operand::Address(t))) = (src, dst) {
                let cond = match mnemonic {
                    "DBcc" | "DBRA" => "f",
                    "DBT" => "t",
                    "DBF" => "f",
                    "DBHI" => "hi",
                    "DBLS" => "ls",
                    "DBCC" => "cc",
                    "DBCS" => "cs",
                    "DBHS" => "cc",
                    "DBLO" => "cs",
                    "DBNE" => "ne",
                    "DBEQ" => "eq",
                    "DBVC" => "vc",
                    "DBVS" => "vs",
                    "DBPL" => "pl",
                    "DBMI" => "mi",
                    "DBGE" => "ge",
                    "DBLT" => "lt",
                    "DBGT" => "gt",
                    "DBLE" => "le",
                    _ => {
                        return Err(AsmError::new(format!(
                            "unknown DBcc condition: {}",
                            mnemonic
                        )));
                    }
                };
                enc_dbcc(cond, *rn, *t as i32, pc + 4)
            } else {
                Err(AsmError::new("DBcc requires Dn and address operands"))
            }
        }

        // TRAP
        "TRAP" => {
            if let Some(Operand::Immediate(v)) = src {
                if *v < 0 || *v > 15 {
                    return Err(AsmError::new("TRAP vector must be 0-15"));
                }
                enc_trap(*v as u8)
            } else {
                Err(AsmError::new("TRAP requires immediate vector operand"))
            }
        }

        // JMP/JSR
        "JMP" => {
            if let Some(d) = src.or(dst) {
                enc_jmp(d, pc + 4, cpu)
            } else {
                Err(AsmError::new("JMP requires destination operand"))
            }
        }
        "JSR" => {
            if let Some(d) = src.or(dst) {
                enc_jsr(d, pc + 4, cpu)
            } else {
                Err(AsmError::new("JSR requires destination operand"))
            }
        }

        // LEA/PEA
        "LEA" => {
            if let (Some(s), Some(Operand::AddrReg(rn))) = (src, dst) {
                enc_lea(s, *rn, pc + 4, cpu)
            } else {
                Err(AsmError::new("LEA requires source and An operands"))
            }
        }
        "PEA" => {
            if let Some(s) = src {
                enc_pea(s, pc + 4, cpu)
            } else {
                Err(AsmError::new("PEA requires source operand"))
            }
        }

        // LINK/UNLK
        "LINK" => {
            let sz = size.unwrap_or("w");
            if let (Some(Operand::AddrReg(rn)), Some(Operand::Immediate(disp))) = (src, dst) {
                enc_link(*rn, *disp, sz, cpu)
            } else {
                Err(AsmError::new("LINK requires An and displacement"))
            }
        }
        "UNLK" => {
            if let Some(Operand::AddrReg(rn)) = src {
                enc_unlk(*rn)
            } else {
                Err(AsmError::new("UNLK requires An operand"))
            }
        }

        // RTD
        "RTD" => {
            if let Some(Operand::Immediate(disp)) = src {
                enc_rtd(imm_word(*disp, "RTD")?)
            } else {
                Err(AsmError::new("RTD requires immediate displacement"))
            }
        }

        // Arithmetic
        "ADD" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `ADD #imm,<ea>` where the destination is not a data
                // register is the ADDI instruction; the register form is
                // handled by enc_add itself.
                (Some(Operand::Immediate(v)), Some(d))
                    if !matches!(d, Operand::DataReg(_) | Operand::AddrReg(_)) =>
                {
                    enc_addi(*v, d, sz, pc + 4, cpu)
                }
                // An as destination *is* ADDA — `ADD.L #2,A1` is how real
                // sources spell it, and every assembler picks the ADDA
                // encoding for it. Without these two arms the address-register
                // destination fell through to `enc_add`, which has no such
                // form and rejected it outright.
                (Some(Operand::Immediate(v)), Some(Operand::AddrReg(rn))) => {
                    enc_adda_imm(*v, *rn, sz)
                }
                (Some(s), Some(Operand::AddrReg(rn))) => enc_adda_ea(s, *rn, sz, pc + 4, cpu),
                (Some(s), Some(d)) => enc_add(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("ADD requires two operands")),
            }
        }
        "SUB" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `SUB #imm,<ea>` where the destination is not a data
                // register is the SUBI instruction; the register form is
                // handled by enc_sub itself.
                (Some(Operand::Immediate(v)), Some(d))
                    if !matches!(d, Operand::DataReg(_) | Operand::AddrReg(_)) =>
                {
                    enc_subi(*v, d, sz, pc + 4, cpu)
                }
                // An as destination is SUBA — see the ADD arm above.
                (Some(Operand::Immediate(v)), Some(Operand::AddrReg(rn))) => {
                    enc_suba_imm(*v, *rn, sz)
                }
                (Some(s), Some(Operand::AddrReg(rn))) => enc_suba_ea(s, *rn, sz, pc + 4, cpu),
                (Some(s), Some(d)) => enc_sub(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("SUB requires two operands")),
            }
        }
        "ADDA" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(Operand::AddrReg(rn))) => {
                    enc_adda_imm(*v, *rn, sz)
                }
                (Some(s), Some(Operand::AddrReg(rn))) => enc_adda_ea(s, *rn, sz, pc + 4, cpu),
                _ => Err(AsmError::new("ADDA requires source and An")),
            }
        }
        "SUBA" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(Operand::AddrReg(rn))) => {
                    enc_suba_imm(*v, *rn, sz)
                }
                (Some(s), Some(Operand::AddrReg(rn))) => enc_suba_ea(s, *rn, sz, pc + 4, cpu),
                _ => Err(AsmError::new("SUBA requires source and An")),
            }
        }
        "ADDQ" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(n)), Some(d)) => {
                    let n = crate::enc_flow::field(*n, 1..=8, "quick immediate")?;
                    enc_addq(n as u8, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("ADDQ requires immediate and destination")),
            }
        }
        "SUBQ" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(n)), Some(d)) => {
                    let n = crate::enc_flow::field(*n, 1..=8, "quick immediate")?;
                    enc_subq(n as u8, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("SUBQ requires immediate and destination")),
            }
        }
        "MULS" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d @ (Operand::DataReg(_) | Operand::RegPair(..)))) => {
                    enc_muls(s, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("MULS requires source and Dn or Dh:Dl")),
            }
        }
        "MULU" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d @ (Operand::DataReg(_) | Operand::RegPair(..)))) => {
                    enc_mulu(s, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("MULU requires source and Dn or Dh:Dl")),
            }
        }
        "DIVS" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d @ (Operand::DataReg(_) | Operand::RegPair(..)))) => {
                    enc_divs(s, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("DIVS requires source and Dn or Dr:Dq")),
            }
        }
        "DIVU" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d @ (Operand::DataReg(_) | Operand::RegPair(..)))) => {
                    enc_divu(s, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("DIVU requires source and Dn or Dr:Dq")),
            }
        }
        "DIVSL" => match (src, dst) {
            (Some(s), Some(d @ Operand::RegPair(..))) => {
                enc_divsl_ul(s, d, pc + 6, cpu, true, "DIVSL")
            }
            _ => Err(AsmError::new("DIVSL requires source and Dr:Dq")),
        },
        "DIVUL" => match (src, dst) {
            (Some(s), Some(d @ Operand::RegPair(..))) => {
                enc_divsl_ul(s, d, pc + 6, cpu, false, "DIVUL")
            }
            _ => Err(AsmError::new("DIVUL requires source and Dr:Dq")),
        },
        "ADDX" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d)) => enc_addx_subx("ADDX", s, d, sz),
                _ => Err(AsmError::new("ADDX requires two operands")),
            }
        }
        "SUBX" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d)) => enc_addx_subx("SUBX", s, d, sz),
                _ => Err(AsmError::new("SUBX requires two operands")),
            }
        }

        // Logic
        "AND" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `AND #imm,<ea>` where the destination is not a data
                // register is the ANDI instruction; the register form is
                // handled by enc_and itself.
                (Some(Operand::Immediate(v)), Some(d))
                    if !matches!(d, Operand::DataReg(_) | Operand::AddrReg(_)) =>
                {
                    enc_andi(*v, d, sz, pc + 4, cpu)
                }
                (Some(s), Some(d)) => enc_and(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("AND requires two operands")),
            }
        }
        "OR" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `OR #imm,<ea>` where the destination is not a data
                // register is the ORI instruction; the register form is
                // handled by enc_or itself.
                (Some(Operand::Immediate(v)), Some(d))
                    if !matches!(d, Operand::DataReg(_) | Operand::AddrReg(_)) =>
                {
                    enc_ori(*v, d, sz, pc + 4, cpu)
                }
                (Some(s), Some(d)) => enc_or(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("OR requires two operands")),
            }
        }
        "EOR" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `EOR #imm,<ea>` is EORI — same aliasing as CMP/CMPI
                // above. EOR proper only takes Dn as its source, so an
                // immediate would otherwise be rejected outright.
                (Some(Operand::Immediate(v)), Some(d)) => enc_eori(*v, d, sz, pc + 4, cpu),
                (Some(Operand::DataReg(rn)), Some(d)) => {
                    let src_op = Operand::DataReg(*rn);
                    enc_eor(&src_op, d, sz, pc + 4, cpu)
                }
                _ => Err(AsmError::new("EOR requires Dn and destination")),
            }
        }
        "NOT" => {
            let sz = size.unwrap_or("w");
            match src.or(dst) {
                Some(d) => enc_not(d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("NOT requires destination operand")),
            }
        }
        "CLR" => {
            let sz = size.unwrap_or("w");
            match src.or(dst) {
                Some(d) => enc_clr(d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("CLR requires destination operand")),
            }
        }
        "NEG" => {
            let sz = size.unwrap_or("w");
            match src.or(dst) {
                Some(d) => enc_neg(d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("NEG requires destination operand")),
            }
        }
        "NEGX" => {
            let sz = size.unwrap_or("w");
            match src.or(dst) {
                Some(d) => enc_negx(d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("NEGX requires destination operand")),
            }
        }
        "TST" => {
            let sz = size.unwrap_or("w");
            match src.or(dst) {
                Some(d) => enc_tst(d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("TST requires destination operand")),
            }
        }
        "EXT" => {
            let sz = size.unwrap_or("w");
            match src {
                Some(Operand::DataReg(rn)) => enc_ext(*rn, sz),
                _ => match dst {
                    Some(Operand::DataReg(rn)) => enc_ext(*rn, sz),
                    _ => Err(AsmError::new("EXT requires Dn operand")),
                },
            }
        }
        "EXTB" => match src {
            Some(Operand::DataReg(rn)) => enc_extb(*rn, cpu),
            _ => match dst {
                Some(Operand::DataReg(rn)) => enc_extb(*rn, cpu),
                _ => Err(AsmError::new("EXTB requires Dn operand")),
            },
        },
        "SWAP" => match src.or(dst) {
            Some(Operand::DataReg(rn)) => enc_swap(*rn),
            _ => Err(AsmError::new("SWAP requires Dn operand")),
        },

        // Shifts
        "ASL" | "ASR" | "LSL" | "LSR" | "ROL" | "ROR" | "ROXL" | "ROXR" | "asl" | "asr" | "lsl"
        | "lsr" | "rol" | "ror" | "roxl" | "roxr" => {
            let sz = size.unwrap_or("w");
            let mn = mnemonic.to_lowercase();
            match (src, dst) {
                // `<shift> #count,Dn` — immediate shift count.
                (Some(Operand::Immediate(n)), Some(Operand::DataReg(rn))) => enc_shift_reg(
                    &mn,
                    crate::enc_flow::field(*n, 1..=8, "shift count")? as u8,
                    *rn,
                    sz,
                ),
                // `<shift> Dm,Dn` — shift count taken from a register.
                // Previously rejected outright ("Shift requires count and
                // Dn"), even though it's the form loops use.
                (Some(Operand::DataReg(count)), Some(Operand::DataReg(rn))) => {
                    enc_shift_reg_count(&mn, *count, *rn, sz)
                }
                // `<shift> <ea>` — single-operand memory shift, always
                // word-sized and by one. With only one operand the parser
                // delivers it as `src`, so matching on `dst` alone missed
                // it and produced "Shift requires destination operand".
                // The written size is passed on, so `lsl.l (a0)` is
                // rejected instead of silently becoming `.w`.
                (Some(d), None) | (None, Some(d)) => enc_shift_mem(&mn, d, sz, pc + 4, cpu),
                // The count may be written, but only 1 has an encoding.
                (Some(Operand::Immediate(1)), Some(d)) => enc_shift_mem(&mn, d, sz, pc + 4, cpu),
                (Some(_), Some(_)) => Err(AsmError::new(format!(
                    "{mnemonic} shifts memory by one bit only; another count needs a data register"
                ))),
                _ => Err(AsmError::new("Shift requires destination operand")),
            }
        }

        // Bit operations
        "BTST" | "BSET" | "BCLR" | "BCHG" | "btst" | "bset" | "bclr" | "bchg" => {
            let mn = mnemonic.to_lowercase();
            match (src, dst) {
                (Some(Operand::Immediate(n)), Some(d)) => {
                    enc_bit_imm(&mn, *n as u16, d, pc + 6, cpu)
                }
                (Some(Operand::DataReg(rn)), Some(d)) => enc_bit_reg(&mn, *rn, d, pc + 4, cpu),
                _ => Err(AsmError::new("Bit operation requires bit and destination")),
            }
        }

        // MOVE family
        "MOVE" => {
            let sz = size.unwrap_or("w");
            // MOVE SR,<ea> / MOVE <ea>,CCR / MOVE <ea>,SR accept a full
            // effective address, not just Dn — `move.w sr,-(sp)` (0x40E7)
            // and `move.w sr,(a0)` (0x40D0) are everywhere in Amiga code.
            // Restricting these to a data register made every other
            // destination fall through to the generic MOVE path, which
            // treated the SR marker as an absolute address and emitted
            // e.g. 0x3F3C FFFE for `move.w sr,-(sp)`.
            if let (Some(s0), Some(d)) = (src, dst)
                && is_special(s0, "SR")
            {
                let (mode, reg, ext) = crate::ea_encode::encode_ea(
                    d,
                    "w",
                    pc + 4,
                    m68k_core::ea_categories::ea::DATA_ALT,
                    cpu,
                )?;
                let mut words = vec![0x40C0 | ((mode as u16) << 3) | (reg as u16)];
                words.extend(ext);
                return Ok(words);
            }
            // MOVE CCR,<ea> — the read direction (68010+). Must be tested
            // before the `to CCR` arm below, since both match on the -1
            // marker and only the operand position tells them apart.
            //
            // Without this arm the CCR marker fell through to the generic
            // MOVE path, which treated `Immediate(-1)` as an ordinary
            // immediate: `MOVE.W CCR,D0` silently assembled to 303C FFFF
            // (`MOVE.W #-1,D0`) instead of 42C0.
            if let (Some(s0), Some(d)) = (src, dst)
                && is_special(s0, "CCR")
            {
                if cpu == "68000" {
                    return Err(AsmError::new("MOVE from CCR requires 68010 or later"));
                }
                let (mode, reg, ext) = crate::ea_encode::encode_ea(
                    d,
                    "w",
                    pc + 4,
                    m68k_core::ea_categories::ea::DATA_ALT,
                    cpu,
                )?;
                let mut words = vec![0x42C0 | ((mode as u16) << 3) | (reg as u16)];
                words.extend(ext);
                return Ok(words);
            }
            if let (Some(s), Some(d0)) = (src, dst)
                && is_special(d0, "CCR")
            {
                let (mode, reg, ext) = crate::ea_encode::encode_ea(
                    s,
                    "w",
                    pc + 4,
                    m68k_core::ea_categories::ea::DATA,
                    cpu,
                )?;
                let mut words = vec![0x44C0 | ((mode as u16) << 3) | (reg as u16)];
                words.extend(ext);
                return Ok(words);
            }
            if let (Some(s), Some(d0)) = (src, dst)
                && is_special(d0, "SR")
            {
                let (mode, reg, ext) = crate::ea_encode::encode_ea(
                    s,
                    "w",
                    pc + 4,
                    m68k_core::ea_categories::ea::DATA,
                    cpu,
                )?;
                let mut words = vec![0x46C0 | ((mode as u16) << 3) | (reg as u16)];
                words.extend(ext);
                return Ok(words);
            }
            // MOVE #imm,SR / MOVE #imm,CCR — the immediate forms, which
            // are how interrupt levels are set all over Amiga code
            // (`move.w #$2700,sr`). Without these the generic MOVE path
            // treated the -1/-2 CCR/SR marker as an ordinary absolute
            // destination address and emitted `39fc <imm> fffe`.
            // verified against reference encodings: 0x46FC/0x44FC + immediate.
            if let (Some(Operand::Immediate(v)), Some(d0)) = (src, dst)
                && is_special(d0, "SR")
            {
                return Ok(vec![0x46FC, imm_word(*v, "SR")?]);
            }
            if let (Some(Operand::Immediate(v)), Some(d0)) = (src, dst)
                && is_special(d0, "CCR")
            {
                return Ok(vec![0x44FC, imm_word(*v, "CCR")?]);
            }
            // MOVE.L An, USP -> from USP (0x4E60 | An)
            // Assembler convention: MOVE An,USP = move from USP to An
            if let (Some(Operand::AddrReg(rn)), Some(d0)) = (src, dst)
                && is_special(d0, "USP")
            {
                return Ok(vec![0x4E60 | (*rn as u16)]);
            }
            // MOVE.L USP, An -> to USP (0x4E68 | An)
            // Assembler convention: MOVE USP,An = move An to USP
            if let (Some(s0), Some(Operand::AddrReg(rn))) = (src, dst)
                && is_special(s0, "USP")
            {
                return Ok(vec![0x4E68 | (*rn as u16)]);
            }
            match (src, dst) {
                (Some(s), Some(d)) => enc_move(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("MOVE requires source and destination")),
            }
        }
        "MOVEA" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(Operand::AddrReg(rn))) => enc_movea(s, *rn, sz, pc + 4, cpu),
                _ => Err(AsmError::new("MOVEA requires source and An")),
            }
        }
        "MOVEQ" => match (src, dst) {
            (Some(Operand::Immediate(v)), Some(Operand::DataReg(rn))) => enc_moveq_checked(*v, *rn),
            _ => Err(AsmError::new("MOVEQ requires immediate and Dn")),
        },
        "MOVEM" => {
            let sz = size.unwrap_or("w");

            // A one-register list (`MOVEM.L A1,-(SP)`) never reaches the
            // list parser: with no `/` or `-` in it, `a1` is recognised as
            // an ordinary register operand long before then. It is still a
            // perfectly good register list of length one — and a common
            // way to save a single register around a routine — so convert
            // it to the mask it denotes here. Bits 0-7 are D0-D7, bits
            // 8-15 A0-A7, the same numbering the list parser produces.
            let as_mask = |op: &Operand| match op {
                Operand::Immediate(mask) => u16::try_from(*mask).ok(),
                Operand::DataReg(n) => Some(1u16 << n),
                Operand::AddrReg(n) => Some(1u16 << (n + 8)),
                _ => None,
            };

            match (src, dst) {
                // Register-to-memory is tried first: when both sides parse
                // as a mask the source is the register list, matching the
                // Immediate arms' original order.
                (Some(s), Some(d)) if as_mask(s).is_some() => {
                    enc_movem_rm(as_mask(s).unwrap(), d, sz, pc + 6, cpu)
                }
                (Some(s), Some(d)) if as_mask(d).is_some() => {
                    enc_movem_mr(s, as_mask(d).unwrap(), sz, pc + 6, cpu)
                }
                _ => Err(AsmError::new(
                    "MOVEM requires register mask and destination/source",
                )),
            }
        }

        // CMP family
        "CMP" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `CMP #imm,<ea>` with a non-register destination is the
                // CMPI instruction. Motorola-syntax assemblers accept the
                // CMP spelling and select CMPI, so rejecting it here
                // ("destination must be a data register") failed on
                // ordinary sources like `CMP.W #150,counter`.
                //
                // A data-register destination keeps the CMP encoding
                // (`B87C xxxx`), which is what those assemblers emit and
                // is one word shorter than the CMPI form.
                (Some(Operand::Immediate(v)), Some(d))
                    if !matches!(d, Operand::DataReg(_) | Operand::AddrReg(_)) =>
                {
                    enc_cmpi(*v, d, sz, pc + 4, cpu)
                }
                // An as destination is CMPA — see the ADD arm above. This
                // covers both `CMP.W A2,A1` and `CMP.L #2,A1`, since CMPA
                // takes its immediate through the ordinary EA path.
                (Some(s), Some(Operand::AddrReg(rn))) => enc_cmpa(s, *rn, sz, pc + 4, cpu),
                (Some(s), Some(d)) => enc_cmp(s, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("CMP requires two operands")),
            }
        }
        "CMPA" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(Operand::AddrReg(rn))) => enc_cmpa(s, *rn, sz, pc + 4, cpu),
                _ => Err(AsmError::new("CMPA requires source and An")),
            }
        }
        "CMPI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(d)) => enc_cmpi(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("CMPI requires immediate and destination")),
            }
        }
        "CMPM" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // `CMPM (Ay)+,(Ax)+` compares destination against source:
                // Ax (the *second* operand) goes in opword bits 11-9 and
                // Ay in bits 2-0, so the pair must be passed destination
                // first. verified against reference encodings:
                // `cmpm.w (a0)+,(a1)+` -> 0xB348, not 0xB149.
                (Some(Operand::AddrRegPostInc(ay)), Some(Operand::AddrRegPostInc(ax))) => {
                    enc_cmpm(*ax, *ay, sz)
                }
                _ => Err(AsmError::new("CMPM requires (An)+ operands")),
            }
        }

        // Immediate instructions
        "ADDI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(d)) => enc_addi(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("ADDI requires immediate and destination")),
            }
        }
        "SUBI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(d)) => enc_subi(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("SUBI requires immediate and destination")),
            }
        }
        "ANDI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                // -1 marks CCR and -2 marks SR (see parse_operand_text);
                // matching any immediate meant both used the same opcode.
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "CCR") => {
                    enc_andi_ccr_sr(imm_byte(*v, "CCR")?, false)
                }
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "SR") => {
                    enc_andi_ccr_sr(imm_word(*v, "SR")?, true)
                }
                (Some(Operand::Immediate(v)), Some(d)) => enc_andi(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("ANDI requires immediate and destination")),
            }
        }
        "ORI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "CCR") => {
                    enc_ori_ccr_sr(imm_byte(*v, "CCR")?, false)
                }
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "SR") => {
                    enc_ori_ccr_sr(imm_word(*v, "SR")?, true)
                }
                (Some(Operand::Immediate(v)), Some(d)) => enc_ori(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("ORI requires immediate and destination")),
            }
        }
        "EORI" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "CCR") => {
                    enc_eori_ccr_sr(imm_byte(*v, "CCR")?, false)
                }
                (Some(Operand::Immediate(v)), Some(d0)) if is_special(d0, "SR") => {
                    enc_eori_ccr_sr(imm_word(*v, "SR")?, true)
                }
                (Some(Operand::Immediate(v)), Some(d)) => enc_eori(*v, d, sz, pc + 4, cpu),
                _ => Err(AsmError::new("EORI requires immediate and destination")),
            }
        }

        // Set conditionally (Scc)
        "ST" | "SF" | "SHI" | "SLS" | "SCC" | "SCS" | "SHS" | "SLO" | "SNE" | "SEQ" | "SVC"
        | "SVS" | "SPL" | "SMI" | "SGE" | "SLT" | "SGT" | "SLE" => {
            let cond = match mnemonic {
                "ST" => "t",
                "SF" => "f",
                "SHI" => "hi",
                "SLS" => "ls",
                "SCC" => "cc",
                "SCS" => "cs",
                "SHS" => "cc",
                "SLO" => "cs",
                "SNE" => "ne",
                "SEQ" => "eq",
                "SVC" => "vc",
                "SVS" => "vs",
                "SPL" => "pl",
                "SMI" => "mi",
                "SGE" => "ge",
                "SLT" => "lt",
                "SGT" => "gt",
                "SLE" => "le",
                _ => unreachable!(),
            };
            let d = src.or(dst);
            match d {
                Some(d) => enc_scc(cond, d, pc + 4, cpu),
                _ => Err(AsmError::new("Scc requires destination operand")),
            }
        }

        // SBCD/ABCD
        "SBCD" => match (src, dst) {
            (Some(Operand::DataReg(dy)), Some(Operand::DataReg(dx))) => enc_sbcd_reg(*dx, *dy),
            (Some(Operand::AddrRegPreDec(ay)), Some(Operand::AddrRegPreDec(ax))) => {
                enc_sbcd_mem(*ax, *ay)
            }
            _ => Err(AsmError::new("SBCD requires Dn,Dn or -(An),-(An) operands")),
        },
        // ABCD/SBCD take either `Dy,Dx` or the *predecrement* memory form
        // `-(Ay),-(Ax)` — not postincrement, which was accepted before and
        // meant `abcd -(a0),-(a1)` was rejected outright. In both forms Rx
        // (the second operand) occupies opword bits 11-9 and Ry the low
        // three bits, so the pair is passed destination-first. Verified
        // against reference encodings: `abcd -(a0),-(a1)` -> 0xC308.
        "ABCD" => match (src, dst) {
            (Some(Operand::DataReg(dy)), Some(Operand::DataReg(dx))) => enc_abcd_reg(*dx, *dy),
            (Some(Operand::AddrRegPreDec(ay)), Some(Operand::AddrRegPreDec(ax))) => {
                enc_abcd_mem(*ax, *ay)
            }
            _ => Err(AsmError::new("ABCD requires Dn,Dn or -(An),-(An) operands")),
        },

        // NBCD/TAS
        "NBCD" => {
            let d = src.or(dst);
            match d {
                Some(d) => enc_nbcd(d, pc + 4, cpu),
                _ => Err(AsmError::new("NBCD requires destination operand")),
            }
        }
        "TAS" => {
            let d = src.or(dst);
            match d {
                Some(d) => enc_tas(d, pc + 4, cpu),
                _ => Err(AsmError::new("TAS requires destination operand")),
            }
        }

        // TRAPcc instructions (68020+)
        "TRAPT" | "TRAPF" | "TRAPHI" | "TRAPLS" | "TRAPCC" | "TRAPCS" | "TRAPHS" | "TRAPLO"
        | "TRAPNE" | "TRAPEQ" | "TRAPVC" | "TRAPVS" | "TRAPPL" | "TRAPMI" | "TRAPGE" | "TRAPLT"
        | "TRAPGT" | "TRAPLE" => {
            let cond = match mnemonic {
                "TRAPT" => "t",
                "TRAPF" => "f",
                "TRAPHI" => "hi",
                "TRAPLS" => "ls",
                "TRAPCC" => "cc",
                "TRAPCS" => "cs",
                "TRAPHS" => "cc",
                "TRAPLO" => "cs",
                "TRAPNE" => "ne",
                "TRAPEQ" => "eq",
                "TRAPVC" => "vc",
                "TRAPVS" => "vs",
                "TRAPPL" => "pl",
                "TRAPMI" => "mi",
                "TRAPGE" => "ge",
                "TRAPLT" => "lt",
                "TRAPGT" => "gt",
                "TRAPLE" => "le",
                _ => unreachable!(),
            };
            let imm = match (src, size) {
                (Some(Operand::Immediate(v)), sz) => Some((*v, sz.unwrap_or("w"))),
                (None, None) => None,
                _ => {
                    return Err(AsmError::new(format!(
                        "{mnemonic} takes no operand, or with .W/.L an immediate"
                    )));
                }
            };
            enc_trapcc(cond, imm, cpu)
        }

        // MOVE to/from SR/CCR/USP
        "MOVEC" => match (src, dst) {
            (Some(s), Some(d)) => crate::enc_flow::enc_movec(s, d, cpu),
            _ => Err(AsmError::new("MOVEC requires two operands")),
        },

        // CHK
        "CHK" => match (src, dst) {
            (Some(s), Some(Operand::DataReg(rn))) => {
                enc_chk(s, *rn, size.unwrap_or("w"), pc + 4, cpu)
            }
            _ => Err(AsmError::new("CHK requires source and Dn")),
        },

        // EXG
        "EXG" => match (src, dst) {
            (Some(Operand::DataReg(rn1)), Some(Operand::DataReg(rn2))) => enc_exg_dd(*rn1, *rn2),
            (Some(Operand::AddrReg(rn1)), Some(Operand::AddrReg(rn2))) => enc_exg_aa(*rn1, *rn2),
            (Some(Operand::DataReg(rn1)), Some(Operand::AddrReg(rn2))) => enc_exg_da(*rn1, *rn2),
            (Some(Operand::AddrReg(rn1)), Some(Operand::DataReg(rn2))) => enc_exg_da(*rn2, *rn1),
            _ => Err(AsmError::new("EXG requires two register operands")),
        },

        // BKPT
        "BKPT" => {
            if let Some(Operand::Immediate(v)) = src {
                enc_bkpt(*v as u8)
            } else {
                Err(AsmError::new("BKPT requires immediate vector operand"))
            }
        }

        // MOVEP
        "MOVEP" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d)) => enc_movep(s, d, sz),
                _ => Err(AsmError::new("MOVEP requires two operands")),
            }
        }

        // MOVES (68010+)
        "MOVES" => {
            let sz = size.unwrap_or("w");
            match (src, dst) {
                (Some(s), Some(d)) => enc_moves(s, d, sz, pc + 6, cpu),
                _ => Err(AsmError::new("MOVES requires two operands")),
            }
        }

        // MOVE16 (68040+)
        "MOVE16" => match (src, dst) {
            (Some(s), Some(d)) => enc_move16(s, d, pc + 2, cpu),
            _ => Err(AsmError::new("MOVE16 requires two operands")),
        },

        // CHK2/CMP2 (68020+)
        "CHK2" | "CMP2" => {
            let sz = size.unwrap_or("w");
            let is_chk2 = mnemonic == "CHK2";
            match (src, dst) {
                (Some(s), Some(d)) => enc_chk2_cmp2(s, d, sz, pc + 6, cpu, is_chk2),
                _ => Err(AsmError::new(format!("{} requires <ea>,Dn/An", mnemonic))),
            }
        }

        // RTM (68020+)
        "RTM" => match src {
            Some(r) => enc_rtm(r),
            None => Err(AsmError::new("RTM requires one operand")),
        },

        // CALLM (68020+)
        "CALLM" => match (src, dst) {
            (Some(a), Some(e)) => enc_callm(a, e, pc + 6, cpu),
            _ => Err(AsmError::new("CALLM requires #arg,<ea>")),
        },

        // Bitfield instructions (68020+): BFxxx ea{offset:width}[,Dn]
        "BFTST" | "BFCHG" | "BFCLR" | "BFSET" | "BFEXTU" | "BFEXTS" | "BFFFO" => match (src, dst) {
            (Some(bf @ Operand::Bitfield(..)), Some(Operand::DataReg(rn)))
                if matches!(mnemonic, "BFEXTU" | "BFEXTS" | "BFFFO") =>
            {
                enc_bitfield(mnemonic, bf, Some(*rn), pc + 6, cpu)
            }
            (Some(bf @ Operand::Bitfield(..)), None)
                if matches!(mnemonic, "BFTST" | "BFCHG" | "BFCLR" | "BFSET") =>
            {
                enc_bitfield(mnemonic, bf, None, pc + 6, cpu)
            }
            _ => Err(AsmError::new(match mnemonic {
                "BFEXTU" | "BFEXTS" | "BFFFO" => {
                    format!("{mnemonic} requires ea{{offset:width}},Dn")
                }
                _ => format!("{mnemonic} requires ea{{offset:width}} and nothing else"),
            })),
        },
        // BFINS Dn,ea{offset:width} - operand order is reversed vs. the other BFxxx forms
        "BFINS" => match (src, dst) {
            (Some(Operand::DataReg(rn)), Some(bf @ Operand::Bitfield(..))) => {
                enc_bitfield("BFINS", bf, Some(*rn), pc + 6, cpu)
            }
            _ => Err(AsmError::new("BFINS requires Dn,ea{offset:width}")),
        },
        // FPU arithmetic instructions (68020/68881+): FADD, FSQRT, FSIN, FCMP, FTST, ...
        _ if fpu_arith_cmd(mnemonic).is_some() => {
            let cmd = fpu_arith_cmd(mnemonic).unwrap();
            match (src, dst) {
                (Some(s), None) => enc_fpu_arith(cmd, s, None, size, pc + 6, cpu),
                (Some(s), Some(d)) => enc_fpu_arith(cmd, s, Some(d), size, pc + 6, cpu),
                _ => Err(AsmError::new(format!(
                    "{} requires an fp register or EA operand",
                    mnemonic
                ))),
            }
        }

        // "Short" FPU instructions (68020/68881+): FSMOVE, FDADD, ... - always <ea>,FPn
        _ if fpu_short_cmd(mnemonic).is_some() => {
            let cmd = fpu_short_cmd(mnemonic).unwrap();
            match (src, dst) {
                (Some(s), Some(Operand::FpReg(fpd))) => {
                    enc_fpu_short(cmd, s, *fpd, size, pc + 6, cpu)
                }
                // The one-operand functions work in place.
                (Some(Operand::FpReg(fp)), None) if is_monadic_short(mnemonic) => {
                    enc_fpu_short(cmd, &Operand::FpReg(*fp), *fp, size, pc + 6, cpu)
                }
                _ => Err(AsmError::new(format!("{} requires <ea>,FPn", mnemonic))),
            }
        }

        // FMOVE: FPn<->FPn, <ea><->FPn, FPU control register<->EA. A `.P`
        // k-factor (`FMOVE.P FPn,<ea>{#k}`/`{Dn}`) is not reachable
        // through this generic two-operand dispatch — it's parsed and
        // encoded as a 3-operand special case in
        // `assembler.rs::encode_instruction_line`, analogous to
        // PACK/UNPK/CAS, since the k-factor is syntactically a third
        // operand (`{...}` suffix on the destination) that this
        // dispatcher's `(src, dst)` shape has no slot for.
        "FMOVE" => match (src, dst) {
            (Some(s), Some(d)) => enc_fmove(s, d, size, None, pc + 6, cpu),
            _ => Err(AsmError::new("FMOVE requires two operands")),
        },

        // FMOVECR #rom_offset,FPn
        "FMOVECR" => match (src, dst) {
            (Some(Operand::Immediate(v)), Some(Operand::FpReg(fpd))) => enc_fmovecr(*v, *fpd),
            _ => Err(AsmError::new("FMOVECR requires #rom_offset,FPn")),
        },

        // FMOVEM: FPn-list<->mem, ctrl-reg-list<->mem
        "FMOVEM" if fmovem_size_mismatch(size, src, dst) => Err(AsmError::new(
            "FMOVEM moves data registers as .X and control registers as .L",
        )),
        "FMOVEM" => match (src, dst) {
            (Some(Operand::Immediate(mask)), Some(d)) if !matches!(d, Operand::FpCtrlList(_)) => {
                enc_fmovem_regs_to_mem(FpRegSet(*mask as u8), d, pc + 6, cpu)
            }
            (Some(s), Some(Operand::Immediate(mask))) => {
                enc_fmovem_mem_to_regs(s, FpRegSet(*mask as u8), pc + 6, cpu)
            }
            // A single FPn (not a `/`-list) parses as Operand::FpReg rather than
            // Operand::Immediate(mask); treat it as a one-register mask.
            (Some(Operand::FpReg(fp)), Some(d)) => {
                enc_fmovem_regs_to_mem(FpRegSet(1 << fp), d, pc + 6, cpu)
            }
            (Some(s), Some(Operand::FpReg(fp))) => {
                enc_fmovem_mem_to_regs(s, FpRegSet(1 << fp), pc + 6, cpu)
            }
            (Some(Operand::FpCtrlList(mask)), Some(d)) => {
                enc_fmovem_ctrl_to_mem(*mask, d, pc + 6, cpu)
            }
            (Some(s), Some(Operand::FpCtrlList(mask))) => {
                enc_fmovem_mem_to_ctrl(s, *mask, pc + 6, cpu)
            }
            // Dynamic list: the register mask is taken from Dn at run time.
            (Some(Operand::DataReg(dn)), Some(d))
                if size.is_none_or(|s| s.eq_ignore_ascii_case("x")) =>
            {
                enc_fmovem_dynamic(*dn, d, true, pc + 6, cpu)
            }
            (Some(s), Some(Operand::DataReg(dn)))
                if size.is_none_or(|s| s.eq_ignore_ascii_case("x")) =>
            {
                enc_fmovem_dynamic(*dn, s, false, pc + 6, cpu)
            }
            _ => Err(AsmError::new(
                "FMOVEM requires a register list/range and an EA operand",
            )),
        },

        // FBcc: FBEQ, FBOGT, FBUN, ... (32 condition codes)
        _ if mnemonic.starts_with("FB") && fpu_cc(&mnemonic[2..]).is_some() => {
            let cc = fpu_cc(&mnemonic[2..]).unwrap();
            match dst.or(src).and_then(branch_target_address) {
                Some(t) => enc_fbcc(cc, t, pc + 2, size),
                _ => Err(AsmError::new(format!(
                    "{} requires an address operand",
                    mnemonic
                ))),
            }
        }

        // FDBcc: FDBEQ, FDBOGT, ... (32 condition codes)
        _ if mnemonic.starts_with("FDB") && fpu_cc(&mnemonic[3..]).is_some() => {
            let cc = fpu_cc(&mnemonic[3..]).unwrap();
            match (src, dst.and_then(branch_target_address)) {
                (Some(Operand::DataReg(rn)), Some(t)) => enc_fdbcc(cc, *rn, t, pc + 4),
                _ => Err(AsmError::new(format!(
                    "{} requires Dn and an address operand",
                    mnemonic
                ))),
            }
        }

        // FScc: FSEQ, FSOGT, ... (32 condition codes) - note: distinct from the FS<op> short-FPU
        // mnemonics (FSMOVE, FSADD, ...), which are matched earlier via fpu_short_cmd.
        _ if mnemonic.starts_with("FS") && fpu_cc(&mnemonic[2..]).is_some() => {
            let cc = fpu_cc(&mnemonic[2..]).unwrap();
            match src.or(dst) {
                Some(d) => enc_fscc(cc, d, pc + 6, cpu),
                _ => Err(AsmError::new(format!(
                    "{} requires a destination operand",
                    mnemonic
                ))),
            }
        }

        // FTRAPcc: FTRAPEQ, FTRAPOGT, ... (32 condition codes)
        _ if mnemonic.starts_with("FTRAP") && fpu_cc(&mnemonic[5..]).is_some() => {
            let cc = fpu_cc(&mnemonic[5..]).unwrap();
            let imm = match (src, size) {
                (Some(Operand::Immediate(v)), sz) => Some((*v, sz.unwrap_or("w"))),
                (None, None) => None,
                _ => {
                    return Err(AsmError::new(format!(
                        "{mnemonic} takes no operand, or with .W/.L an immediate"
                    )));
                }
            };
            enc_ftrapcc(cc, imm)
        }

        // FSAVE / FRESTORE
        "FSAVE" => match src.or(dst) {
            Some(d) => enc_fsave(d, pc + 4, cpu),
            _ => Err(AsmError::new("FSAVE requires a destination operand")),
        },
        "FRESTORE" => match src.or(dst) {
            Some(s) => enc_frestore(s, pc + 4, cpu),
            _ => Err(AsmError::new("FRESTORE requires a source operand")),
        },

        // FNOP
        "FNOP" => Ok(enc_fnop()),

        // PBcc, PDBcc, PScc, PTRAPcc (68851)
        _ if pmmu_conditional(mnemonic).is_some() => {
            let (kind, cc) = pmmu_conditional(mnemonic).unwrap();
            let err = |what: &str| Err(AsmError::new(format!("{mnemonic} requires {what}")));
            match kind {
                PmmuCond::Branch => match dst.or(src).and_then(branch_target_address) {
                    Some(t) => enc_pbcc(cc, t, pc + 2, size),
                    None => err("an address operand"),
                },
                PmmuCond::DecrementBranch => match (src, dst.and_then(branch_target_address)) {
                    (Some(Operand::DataReg(rn)), Some(t)) => enc_pdbcc(cc, *rn, t, pc + 4),
                    _ => err("Dn and an address operand"),
                },
                PmmuCond::Set => match src.or(dst) {
                    Some(d) => enc_pscc(cc, d, pc + 6, cpu),
                    None => err("a destination operand"),
                },
                PmmuCond::Trap => match src.or(dst) {
                    None => enc_ptrapcc(cc, None),
                    Some(Operand::Immediate(v)) => enc_ptrapcc(cc, Some((*v, size.unwrap_or("w")))),
                    Some(_) => err("an immediate operand or none"),
                },
            }
        }

        // HALT / PULSE (68060 emulator support)
        "HALT" => Ok(vec![0x4AC8]),
        "PULSE" => Ok(vec![0x4ACC]),

        // PTESTR/PTESTW FC,<ea>,#level[,An] (68030+) require 3-4 operands
        // and are handled in Assembler::encode_instruction_line, like
        // PFLUSH/CAS/PACK/UNPK/CAS2 — encode_instruction only carries two.
        "PTESTR" | "PTESTW" => Err(AsmError::new(
            "PTESTR/PTESTW require 3-4 operands (FC,<ea>,#level[,An]); use the assembler's line-level dispatch",
        )),

        "PFLUSHA" => enc_pflusha(cpu),
        "PFLUSHAN" => enc_pflushan(cpu),

        // PFLUSHN base verified against reference output for
        // `pflushn (a0)` -> F500 (opmode 00 in the 68040 PFLUSH family's
        // bits 4-3, register in bits 2-0). The previous 0xF518 didn't match
        // any of that family's four opmodes.
        "PFLUSHN" => match src.or(dst) {
            Some(d) => enc_mmu_single_reg(0xF500, d, "68040", cpu),
            _ => Err(AsmError::new("PFLUSHN requires An or (An)")),
        },
        "PLPAW" => match src.or(dst) {
            Some(d) => enc_mmu_single_reg(0xF588, d, "68060", cpu),
            _ => Err(AsmError::new("PLPAW requires An or (An)")),
        },
        "PLPAR" => match src.or(dst) {
            Some(d) => enc_mmu_single_reg(0xF5C8, d, "68060", cpu),
            _ => Err(AsmError::new("PLPAR requires An or (An)")),
        },

        // LPSTOP #data (68060)
        "LPSTOP" => match src {
            Some(Operand::Immediate(v)) => enc_lpstop(*v, cpu),
            _ => Err(AsmError::new("LPSTOP requires an immediate operand")),
        },

        // Cache line ops (68040): CINVL/CINVP/CPUSHL/CPUSHP <cache>,(An),
        // where <cache> is the 2-bit scope field: NC=0, DC=1, IC=2, BC=3.
        // Both `#1` and the conventional names (`cinvl dc,(a0)`) are
        // accepted — the Motorola docs use the names, and
        // they can't be resolved in the generic operand parser because
        // `DC`/`BC` collide with the DC directive and with ordinary
        // labels; here the mnemonic makes the context unambiguous.
        "CINVL" => match (cache_scope(src), dst) {
            (Some(cache), Some(a)) => enc_cache_line_op(false, cache, a, cpu),
            _ => Err(AsmError::new("CINVL requires #cache,(An)")),
        },
        "CINVP" => match (cache_scope(src), dst) {
            (Some(cache), Some(a)) => enc_cache_page_op(false, cache, a, cpu),
            _ => Err(AsmError::new("CINVP requires #cache,(An)")),
        },
        "CPUSHL" => match (cache_scope(src), dst) {
            (Some(cache), Some(a)) => enc_cache_line_op(true, cache, a, cpu),
            _ => Err(AsmError::new("CPUSHL requires #cache,(An)")),
        },
        "CPUSHP" => match (cache_scope(src), dst) {
            (Some(cache), Some(a)) => enc_cache_page_op(true, cache, a, cpu),
            _ => Err(AsmError::new("CPUSHP requires #cache,(An)")),
        },

        // CINVA/CPUSHA <cache> (no address register — verified against
        // Reference encoding: `cinva bc`/`cinva ic`/`cinva dc` take only a cache scope).
        "CINVA" => match cache_scope(src.or(dst)) {
            Some(cache) => enc_cinva(cache, cpu),
            _ => Err(AsmError::new("CINVA requires #cache")),
        },
        "CPUSHA" => match cache_scope(src.or(dst)) {
            Some(cache) => enc_cpusha(cache, cpu),
            _ => Err(AsmError::new("CPUSHA requires #cache")),
        },

        // PSAVE / PRESTORE (68030+)
        "PSAVE" => match src.or(dst) {
            Some(d) => enc_psave(d, pc + 4, cpu),
            _ => Err(AsmError::new("PSAVE requires a destination operand")),
        },
        "PRESTORE" => match src.or(dst) {
            Some(s) => enc_prestore(s, pc + 4, cpu),
            _ => Err(AsmError::new("PRESTORE requires a source operand")),
        },

        // FSINCOS/PFLUSH/CAS/PACK/UNPK take 3 operands and must go through
        // encode_instruction_ex instead, since this function only carries two.
        // `FSINCOS.X <ea>,FPc:FPs` — the colon spelling every Motorola
        // assembler uses. It arrives here as two operands (the pair is a
        // single `RegPair`), so it is handled directly rather than being
        // pushed to the 3-operand path, which only sees `src,FPc,FPs`.
        "FSINCOS" => match (src, dst) {
            (Some(s), Some(Operand::RegPair(cos_dst, sin_dst))) => {
                enc_fsincos(s, *cos_dst, *sin_dst, size, pc + 6, cpu)
            }
            _ => Err(AsmError::new(
                "FSINCOS requires src,FPc:FPs (or src,FPcos,FPsin)",
            )),
        },
        // `PFLUSH #fc,#mask` — the two-operand form, without an EA.
        // The three-operand `#fc,#mask,<ea>` spelling goes through
        // encode_instruction_ex instead.
        "PFLUSH" => match (src, dst) {
            (Some(Operand::Immediate(fc)), Some(Operand::Immediate(mask))) => {
                enc_pflush_no_ea(crate::enc_mmu::fc_immediate(*fc, cpu)?, *mask, false, cpu)
            }
            _ => Err(AsmError::new("PFLUSH requires #fc,#mask or #fc,#mask,<ea>")),
        },
        // CAS/CAS2/PACK/UNPK (68020+) are handled directly in assembler.rs's pass-2 dispatch
        // (they need raw operand text, or 3+ operands not representable by this signature).

        // Unknown
        _ => Err(AsmError::new(format!("unknown mnemonic: {}", mnemonic))),
    }
}

/// Encode a single instruction that may need a third operand (currently only FSINCOS).
/// Delegates to [`encode_instruction`] for every other mnemonic.
pub fn encode_instruction_ex(
    mnemonic: &str,
    size: Option<&str>,
    src: Option<&Operand>,
    dst: Option<&Operand>,
    extra: Option<&Operand>,
    pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    if mnemonic == "FSINCOS" {
        return match (src, dst, extra) {
            (Some(s), Some(Operand::FpReg(cos_dst)), Some(Operand::FpReg(sin_dst))) => {
                enc_fsincos(s, *cos_dst, *sin_dst, size, pc + 6, cpu)
            }
            _ => Err(AsmError::new("FSINCOS requires src,FPcos,FPsin")),
        };
    }
    if mnemonic == "PFLUSH" {
        return match (src, dst, extra) {
            (Some(Operand::Immediate(fc)), Some(Operand::Immediate(mask)), Some(ea_op)) => {
                enc_pflush(
                    crate::enc_mmu::fc_immediate(*fc, cpu)?,
                    *mask,
                    ea_op,
                    false,
                    pc + 6,
                    cpu,
                )
            }
            // Two operands: the no-EA form.
            (Some(Operand::Immediate(fc)), Some(Operand::Immediate(mask)), None) => {
                enc_pflush_no_ea(crate::enc_mmu::fc_immediate(*fc, cpu)?, *mask, false, cpu)
            }
            _ => Err(AsmError::new("PFLUSH requires #fc,#mask or #fc,#mask,<ea>")),
        };
    }
    encode_instruction(mnemonic, size, src, dst, pc, cpu)
}

/// Whether `cc` is a condition of the family that `prefix` starts: `s` and
/// `trap` test the CPU's flags, `f...` the FPU's.
pub(crate) fn is_condition(prefix: &str, cc: &str) -> bool {
    match prefix.as_bytes().first() {
        Some(b'f') => fpu_cc(&cc.to_ascii_uppercase()).is_some(),
        _ => matches!(
            cc,
            "t" | "f"
                | "hi"
                | "ls"
                | "cc"
                | "hs"
                | "cs"
                | "lo"
                | "ne"
                | "eq"
                | "vc"
                | "vs"
                | "pl"
                | "mi"
                | "ge"
                | "lt"
                | "gt"
                | "le"
        ),
    }
}

/// The single- and double-rounding forms of the one-operand functions.
fn is_monadic_short(mnemonic: &str) -> bool {
    matches!(
        mnemonic,
        "FSABS" | "FSNEG" | "FSSQRT" | "FDABS" | "FDNEG" | "FDSQRT"
    )
}

fn fmovem_size_mismatch(size: Option<&str>, src: Option<&Operand>, dst: Option<&Operand>) -> bool {
    let control = [src, dst]
        .iter()
        .any(|op| matches!(op, Some(Operand::FpCtrlList(_))));
    size.is_some_and(|s| !s.eq_ignore_ascii_case(if control { "l" } else { "x" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use m68k_core::operands::BitfieldSpec;

    fn words_to_bytes(words: &[u16]) -> String {
        words
            .iter()
            .flat_map(|w| w.to_be_bytes())
            .map(|b| format!("{:02x}", b))
            .collect()
    }

    /// Regression: `MOVE from CCR` had no dispatch arm, so the CCR marker
    /// (`Immediate(-1)`) fell through to the generic MOVE path, which
    /// treated it as an ordinary immediate. `MOVE.W CCR,D0` silently
    /// assembled to 303C FFFF (`MOVE.W #-1,D0`) instead of 42C0 — a
    /// completely different instruction, with no error.
    ///
    /// Reference encodings: `MOVE.W CCR,D0` -> 42C0,
    /// `MOVE.W CCR,(A0)` -> 42D0, `MOVE.W D0,CCR` -> 44C0.
    #[test]
    fn test_move_from_ccr() {
        let ccr = Operand::Special("CCR".to_string());

        let words = encode_instruction(
            "MOVE",
            Some("w"),
            Some(&ccr),
            Some(&Operand::DataReg(0)),
            0,
            "68010",
        )
        .unwrap();
        assert_eq!(words_to_bytes(&words), "42c0");

        let words = encode_instruction(
            "MOVE",
            Some("w"),
            Some(&ccr),
            Some(&Operand::AddrRegIndirect(0)),
            0,
            "68010",
        )
        .unwrap();
        assert_eq!(words_to_bytes(&words), "42d0");

        // The write direction must keep working — both arms match on the
        // same marker and are told apart only by operand position.
        let words = encode_instruction(
            "MOVE",
            Some("w"),
            Some(&Operand::DataReg(0)),
            Some(&ccr),
            0,
            "68010",
        )
        .unwrap();
        assert_eq!(words_to_bytes(&words), "44c0");

        // MOVE from CCR is 68010+; on a 68000 it must be rejected rather
        // than silently encoded.
        assert!(
            encode_instruction(
                "MOVE",
                Some("w"),
                Some(&ccr),
                Some(&Operand::DataReg(0)),
                0,
                "68000"
            )
            .is_err()
        );
    }

    /// Regression: `FSINCOS <ea>,FPc:FPs` — the colon spelling every
    /// Motorola assembler uses — was rejected outright; only a
    /// three-operand `src,FPc,FPs` form existed, which no assembler
    /// writes that way.
    ///
    /// Reference encoding: `FSINCOS.X FP0,FP1:FP2` -> F200 0131.
    #[test]
    fn test_fsincos_register_pair_syntax() {
        let words = encode_instruction(
            "FSINCOS",
            Some("x"),
            Some(&Operand::FpReg(0)),
            // FPc:FPs arrives as a RegPair — cos in .0, sin in .1.
            Some(&Operand::RegPair(1, 2)),
            0,
            "68040",
        )
        .unwrap();
        assert_eq!(words_to_bytes(&words), "f2000131");
    }

    /// Regression: `PFLUSH #fc,#mask` (no EA) was rejected — only the
    /// three-operand `#fc,#mask,<ea>` form existed. The two-operand form
    /// has a different extension word: mode `100` at bits 12-10 rather
    /// than `110`, and the opword carries no EA field.
    ///
    /// Reference encodings: `PFLUSH #0,#0` -> F000 3010,
    /// `PFLUSH #2,#0` -> F000 3012, `PFLUSH #0,#4` -> F000 3090,
    /// `PFLUSH #3,#7` -> F000 30F3.
    #[test]
    fn test_pflush_without_effective_address() {
        for (fc, mask, expected) in [
            (0i64, 0i64, "f0003010"),
            (2, 0, "f0003012"),
            (0, 4, "f0003090"),
            (3, 7, "f00030f3"),
        ] {
            let words = encode_instruction(
                "PFLUSH",
                None,
                Some(&Operand::Immediate(fc)),
                Some(&Operand::Immediate(mask)),
                0,
                "68030",
            )
            .unwrap();
            assert_eq!(words_to_bytes(&words), expected, "PFLUSH #{},#{}", fc, mask);
        }

        // From the 68020 (with a 68851) on.
        assert!(
            encode_instruction(
                "PFLUSH",
                None,
                Some(&Operand::Immediate(0)),
                Some(&Operand::Immediate(0)),
                0,
                "68010"
            )
            .is_err()
        );
    }

    #[test]
    fn test_bftst_reference_bytes() {
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(0)),
            Box::new(BitfieldSpec::Immediate(4)),
            Box::new(BitfieldSpec::Immediate(8)),
        );
        let words = encode_instruction("BFTST", None, Some(&bf), None, 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "e8c00108");
    }

    #[test]
    fn test_bfextu_matches_reference() {
        // verified against reference output for
        // `bfextu d1{d2:d3},d4`.
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(1)),
            Box::new(BitfieldSpec::DataReg(2)),
            Box::new(BitfieldSpec::DataReg(3)),
        );
        let dst = Operand::DataReg(4);
        let words = encode_instruction("BFEXTU", None, Some(&bf), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "e9c148a3");
    }

    #[test]
    fn test_bfins_reference_bytes() {
        let src = Operand::DataReg(0);
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(1)),
            Box::new(BitfieldSpec::Immediate(4)),
            Box::new(BitfieldSpec::Immediate(8)),
        );
        let words = encode_instruction("BFINS", None, Some(&src), Some(&bf), 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "efc10108");
    }

    #[test]
    fn test_bfset_reference_bytes() {
        let bf = Operand::Bitfield(
            Box::new(Operand::AddrRegIndirect(0)),
            Box::new(BitfieldSpec::Immediate(0)),
            Box::new(BitfieldSpec::Immediate(32)),
        );
        let words = encode_instruction("BFSET", None, Some(&bf), None, 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "eed00000");
    }

    #[test]
    fn test_bfffo_matches_reference() {
        // verified against reference output for
        // `bfffo d2{8:d5},d3`.
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(2)),
            Box::new(BitfieldSpec::Immediate(8)),
            Box::new(BitfieldSpec::DataReg(5)),
        );
        let dst = Operand::DataReg(3);
        let words = encode_instruction("BFFFO", None, Some(&bf), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "edc23225");
    }

    #[test]
    fn test_bfchg_matches_reference() {
        // verified against reference output for `bfchg d1{d2:16}`.
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(1)),
            Box::new(BitfieldSpec::DataReg(2)),
            Box::new(BitfieldSpec::Immediate(16)),
        );
        let words = encode_instruction("BFCHG", None, Some(&bf), None, 0, "68020").unwrap();
        assert_eq!(words_to_bytes(&words), "eac10890");
    }

    #[test]
    fn test_bftst_68000_fails() {
        let bf = Operand::Bitfield(
            Box::new(Operand::DataReg(0)),
            Box::new(BitfieldSpec::Immediate(0)),
            Box::new(BitfieldSpec::Immediate(8)),
        );
        assert!(encode_instruction("BFTST", None, Some(&bf), None, 0, "68000").is_err());
    }

    #[test]
    fn test_encode_nop() {
        let words = encode_instruction("NOP", None, None, None, 0, "68000").unwrap();
        assert_eq!(words, vec![0x4E71]);
    }

    #[test]
    fn test_encode_add_b() {
        let src = Operand::DataReg(0);
        let dst = Operand::DataReg(1);
        let words =
            encode_instruction("ADD", Some("b"), Some(&src), Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0xD200]);
    }

    #[test]
    fn test_encode_moveq() {
        let src = Operand::Immediate(42);
        let dst = Operand::DataReg(0);
        let words = encode_instruction("MOVEQ", None, Some(&src), Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x702A]);
    }

    #[test]
    fn test_encode_bra() {
        let dst = Operand::Address(0x100);
        let words = encode_instruction("BRA", None, None, Some(&dst), 0xFE, "68000").unwrap();
        // PC after opword = 0xFE + 2 = 0x100, disp = 0x100 - 0x100 = 0.
        // disp==0's low byte (0x00) is the reserved word-displacement-form
        // marker, so this must NOT encode as the 1-word short form (which
        // would be indistinguishable from BRA.w with a 0 low byte to the
        // CPU) — it must fall through to the explicit word form instead.
        assert_eq!(words, vec![0x6000, 0x0000]);
    }

    #[test]
    fn test_encode_rts() {
        let words = encode_instruction("RTS", None, None, None, 0, "68000").unwrap();
        assert_eq!(words, vec![0x4E75]);
    }

    #[test]
    fn test_encode_negx() {
        let dst = Operand::DataReg(0);
        let words = encode_instruction("NEGX", Some("b"), None, Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x4000]);
    }

    #[test]
    fn test_encode_extb() {
        let src = Operand::DataReg(0);
        let words = encode_instruction("EXTB", None, Some(&src), None, 0, "68020").unwrap();
        assert_eq!(words, vec![0x49C0]);
    }

    #[test]
    fn test_encode_addx() {
        let src = Operand::DataReg(0);
        let dst = Operand::DataReg(1);
        let words =
            encode_instruction("ADDX", Some("l"), Some(&src), Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0xD380]);
    }

    #[test]
    fn test_encode_scc_eq() {
        let dst = Operand::DataReg(0);
        let words = encode_instruction("SEQ", None, None, Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x57C0]);
    }

    #[test]
    fn test_encode_scc_gt() {
        let dst = Operand::DataReg(2);
        let words = encode_instruction("SGT", None, None, Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x5EC2]);
    }

    #[test]
    fn test_encode_trapcc_eq() {
        // Reference encoding: trapeq -> 0x57FC
        let words = encode_instruction("TRAPEQ", None, None, None, 0, "68020").unwrap();
        assert_eq!(words, vec![0x57FC]);
    }

    #[test]
    fn test_encode_trapcc_ne_word() {
        // Reference encoding: trapne.w #$1234 -> 0x56FA, 0x1234
        let src = Operand::Immediate(0x1234);
        let words = encode_instruction("TRAPNE", Some("w"), Some(&src), None, 0, "68020").unwrap();
        assert_eq!(words, vec![0x56FA, 0x1234]);
    }

    #[test]
    fn test_encode_move_an_to_usp() {
        // MOVE A0,USP → from USP (0x4E60 | 0 = 0x4E60)
        let src = Operand::AddrReg(0);
        let dst = Operand::Special("USP".to_string());
        let words =
            encode_instruction("MOVE", Some("l"), Some(&src), Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x4E60]);
    }

    #[test]
    fn test_encode_move_usp_to_an() {
        // MOVE USP,A0 → to USP (0x4E68 | 0 = 0x4E68)
        let src = Operand::Special("USP".to_string());
        let dst = Operand::AddrReg(0);
        let words =
            encode_instruction("MOVE", Some("l"), Some(&src), Some(&dst), 0, "68000").unwrap();
        assert_eq!(words, vec![0x4E68]);
    }

    #[test]
    fn test_encode_trapcc_68000_fails() {
        assert!(encode_instruction("TRAPEQ", None, None, None, 0, "68000").is_err());
    }

    #[test]
    fn test_encode_extb_68000_fails() {
        let src = Operand::DataReg(0);
        assert!(encode_instruction("EXTB", None, Some(&src), None, 0, "68000").is_err());
    }

    // FPU dispatcher tests. Reference bytes verified against reference output
    // unless noted otherwise.

    #[test]
    fn test_dispatch_fadd_reg_reg() {
        let src = Operand::FpReg(1);
        let dst = Operand::FpReg(2);
        let words = encode_instruction("FADD", None, Some(&src), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF200, 0x0522]);
    }

    #[test]
    fn test_dispatch_fsqrt_single_operand() {
        let fp0 = Operand::FpReg(0);
        let words = encode_instruction("FSQRT", None, Some(&fp0), None, 0, "68020").unwrap();
        assert_eq!(words, vec![0xF200, 0x0004]);
    }

    #[test]
    fn test_dispatch_fmove_ea_to_reg() {
        let src = Operand::DataReg(0);
        let dst = Operand::FpReg(1);
        let words =
            encode_instruction("FMOVE", Some("s"), Some(&src), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF200, 0x4480]);
    }

    #[test]
    fn test_dispatch_fmovecr() {
        let src = Operand::Immediate(0);
        let dst = Operand::FpReg(0);
        let words =
            encode_instruction("FMOVECR", None, Some(&src), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF200, 0x5C00]);
    }

    #[test]
    fn test_dispatch_fsmove_short_op() {
        let src = Operand::DataReg(0);
        let dst = Operand::FpReg(1);
        let words = encode_instruction("FSMOVE", None, Some(&src), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF200, 0x50C0]);
    }

    #[test]
    fn test_dispatch_fmovem_range_to_predec_bugfix() {
        // fmovem fp0-fp3,-(a7): a pure range without a '/' - the parser must
        // recognize this form, not just slash-separated lists.
        // Reference encoding: fmovem fp0-fp3,-(a7) -> f227e00f
        let src = Operand::Immediate(0b1111);
        let dst = Operand::AddrRegPreDec(7);
        let words = encode_instruction("FMOVEM", None, Some(&src), Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF227, 0xE00F]);
    }

    #[test]
    fn test_dispatch_fbeq() {
        let dst = Operand::Address(0x1010);
        let words = encode_instruction("FBEQ", None, None, Some(&dst), 0x1000, "68020").unwrap();
        assert_eq!(words, vec![0xF281, 0x000E]);
    }

    #[test]
    fn test_dispatch_fdbeq() {
        // Reference encoding: fdbeq d0,$1010 (at pc=$1000) -> f2480001000c
        let src = Operand::DataReg(0);
        let dst = Operand::Address(0x1010);
        let words =
            encode_instruction("FDBEQ", None, Some(&src), Some(&dst), 0x1000, "68020").unwrap();
        assert_eq!(words, vec![0xF248, 0x0001, 0x000C]);
    }

    #[test]
    fn test_dispatch_fseq() {
        let dst = Operand::DataReg(0);
        let words = encode_instruction("FSEQ", None, None, Some(&dst), 0, "68020").unwrap();
        assert_eq!(words, vec![0xF240, 0x0001]);
    }

    #[test]
    fn test_dispatch_ftrapeq_no_operand() {
        // Reference encoding: ftrapeq -> f27c0001
        let words = encode_instruction("FTRAPEQ", None, None, None, 0, "68020").unwrap();
        assert_eq!(words, vec![0xF27C, 0x0001]);
    }

    #[test]
    fn test_dispatch_fsave_frestore_fnop() {
        let predec = Operand::AddrRegPreDec(0);
        assert_eq!(
            encode_instruction("FSAVE", None, Some(&predec), None, 0, "68020").unwrap(),
            vec![0xF320]
        );
        let postinc = Operand::AddrRegPostInc(0);
        assert_eq!(
            encode_instruction("FRESTORE", None, Some(&postinc), None, 0, "68020").unwrap(),
            vec![0xF358]
        );
        assert_eq!(
            encode_instruction("FNOP", None, None, None, 0, "68020").unwrap(),
            vec![0xF280, 0x0000]
        );
    }

    #[test]
    fn test_dispatch_fsincos_via_ex() {
        // Reference encoding: fsincos fp1,fp2:fp3 -> f20005b2
        let src = Operand::FpReg(1);
        let cos = Operand::FpReg(2);
        let sin = Operand::FpReg(3);
        let words = encode_instruction_ex(
            "FSINCOS",
            None,
            Some(&src),
            Some(&cos),
            Some(&sin),
            0,
            "68020",
        )
        .unwrap();
        assert_eq!(words, vec![0xF200, 0x05B2]);
    }

    #[test]
    fn test_dispatch_fsincos_via_plain_encode_instruction_errors() {
        let src = Operand::FpReg(1);
        let cos = Operand::FpReg(2);
        assert!(encode_instruction("FSINCOS", None, Some(&src), Some(&cos), 0, "68020").is_err());
    }
}
