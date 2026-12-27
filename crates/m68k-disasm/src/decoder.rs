//! Instruction decoder for the m68k disassembler.

use std::collections::HashMap;

use m68k_core::addressing::{
    EAOperand, InstructionStream, OperandTrait, cpu_level, decode_ea, sign_extend_8, sign_extend_16,
};
use m68k_core::opcodes::{ParserType, opcode_patterns};

pub const CONDITION_CODES: [&str; 16] = [
    "t", "f", "hi", "ls", "cc", "cs", "ne", "eq", "vc", "vs", "pl", "mi", "ge", "lt", "gt", "le",
];

#[derive(Debug, Clone)]
pub struct DecodedInstruction {
    pub address: u32,
    pub raw_bytes: Vec<u8>,
    pub mnemonic: String,
    pub operands: Vec<DecodedOperand>,
    pub target_address: Option<u32>,
}

impl DecodedInstruction {
    pub fn format(&self, labels: &HashMap<u32, String>) -> String {
        let ops: Vec<String> = self.operands.iter().map(|op| op.format(labels)).collect();
        let ops_str = ops.join(", ");
        if ops_str.is_empty() {
            self.mnemonic.clone()
        } else if self.mnemonic.len() < 8 {
            format!("{:<8}{}", self.mnemonic, ops_str)
        } else {
            format!("{} {}", self.mnemonic, ops_str)
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecodedOperand {
    pub ea: Option<EAOperand>,
    pub special: Option<String>,
    /// Text appended directly after the formatted operand with no
    /// separator, e.g. `{#5}`/`{d3}` for an FMOVE.P k-factor — unlike a
    /// second `DecodedOperand` (which `format()` joins with `", "`), a
    /// k-factor is syntactically part of the same operand, not a
    /// separate one.
    pub suffix: Option<String>,
}

impl DecodedOperand {
    pub fn from_ea(ea: EAOperand) -> Self {
        Self {
            ea: Some(ea),
            special: None,
            suffix: None,
        }
    }

    pub fn special(name: impl Into<String>) -> Self {
        Self {
            ea: None,
            special: Some(name.into()),
            suffix: None,
        }
    }

    /// An EA operand with a trailing suffix appended with no separator
    /// (e.g. `(a0){#5}` for an FMOVE.P static k-factor).
    pub fn from_ea_with_suffix(ea: EAOperand, suffix: impl Into<String>) -> Self {
        Self {
            ea: Some(ea),
            special: None,
            suffix: Some(suffix.into()),
        }
    }

    pub fn format(&self, labels: &HashMap<u32, String>) -> String {
        let base = if let Some(ea) = &self.ea {
            ea.format(labels)
        } else if let Some(s) = &self.special {
            s.clone()
        } else {
            String::new()
        };
        match &self.suffix {
            Some(suffix) => base + suffix,
            None => base,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DataWordInstruction {
    pub address: u32,
    pub raw_bytes: Vec<u8>,
    pub val: u16,
}

impl DataWordInstruction {
    pub fn format(&self, _labels: &HashMap<u32, String>) -> String {
        format!("dc.w     ${:04x}", self.val)
    }
}

#[derive(Debug, Clone)]
pub enum DecodeResult {
    Instruction(DecodedInstruction),
    DataWord(DataWordInstruction),
}

/// Which pattern field describes the EA sitting in the opword's standard
/// bits (mode 5-3, register 2-0), for the parsers that put one there.
///
/// The distinction matters: `src_ea`/`dst_ea` follow *operand order*, not
/// bit position. For `MOVEM D0-D7,-(SP)` the opword's EA field is the
/// destination and `src_ea` describes the register list, so checking the
/// wrong field rejects a perfectly ordinary instruction.
#[derive(PartialEq)]
enum StandardEa {
    Source,
    Destination,
}

fn standard_ea_role(parser: ParserType) -> Option<StandardEa> {
    use StandardEa::{Destination, Source};
    Some(match parser {
        ParserType::Move
        | ParserType::Movea
        | ParserType::EaReg
        | ParserType::Adda
        | ParserType::Chk
        | ParserType::Lea
        | ParserType::MoveToCcr
        | ParserType::MoveToSr
        | ParserType::Cmpa
        | ParserType::Cmp
        | ParserType::Muls
        | ParserType::Mulu
        | ParserType::Divs
        | ParserType::Divu
        | ParserType::Jmp
        | ParserType::Jsr
        | ParserType::Pea
        | ParserType::MovemMr
        | ParserType::Callm
        | ParserType::Chk2Cmp2
        | ParserType::DivLong
        | ParserType::MulLong => Source,
        ParserType::RegEa
        | ParserType::ImmEa
        | ParserType::Quick
        | ParserType::BitReg
        | ParserType::BitImm
        | ParserType::MoveFromSr
        | ParserType::MoveFromCcr
        | ParserType::Eor
        | ParserType::Nbcd
        | ParserType::Neg
        | ParserType::Negx
        | ParserType::Not
        | ParserType::Tas
        | ParserType::Tst
        | ParserType::SingleEa
        | ParserType::Scc
        | ParserType::MovemRm
        | ParserType::Cas
        | ParserType::Clr
        | ParserType::Cmpi
        | ParserType::Moves
        | ParserType::ShiftMem => Destination,
        _ => return None,
    })
}

/// Whether the opword's EA field names an addressing mode this instruction
/// actually allows.
///
/// The patterns have always carried `src_ea`/`dst_ea`, but nothing
/// consulted them, so the disassembler rendered encodings that do not
/// exist — `ori.b #$50,a2` out of a data region, for instance, where byte
/// access to an address register is not an addressing mode at all.
/// Rejecting the pattern here lets `decode_next` fall through to the next
/// candidate and ultimately to a `dc.w`, which is what such bytes are.
///
/// A category of 0 means "not filled in", not "nothing allowed", so those
/// patterns are left alone rather than having everything rejected.
fn ea_field_is_legal_for(op: u16, pat: &m68k_core::opcodes::OpcodePattern) -> bool {
    let mode = ((op >> 3) & 0x7) as u8;
    let reg = (op & 0x7) as u8;
    let category = match standard_ea_role(pat.parser) {
        Some(StandardEa::Source) => pat.src_ea,
        Some(StandardEa::Destination) => pat.dst_ea,
        None => return true,
    };
    if category == 0 {
        // Nothing filled in, so the only thing to check is what holds for
        // every written operand: PC-relative and immediate forms cannot be
        // written to. BTST only reads its operand and takes both.
        return !(standard_ea_role(pat.parser) == Some(StandardEa::Destination)
            && mode == 7
            && reg > 1
            && pat.mnemonic != "BTST");
    }
    m68k_core::ea_categories::ea_matches(mode, reg, category)
}

pub fn decode_next(
    stream: &mut InstructionStream,
    cpu_limit: &str,
) -> Result<(u32, DecodeResult), String> {
    let inst_pc = stream.current_pc();
    let start_offset = stream.offset;
    let op = stream.read_word()?;

    let patterns = opcode_patterns();
    let limit_level = cpu_level(cpu_limit);
    for pat in patterns {
        if (op & pat.mask) != pat.value {
            continue;
        }
        if cpu_level(pat.cpu) > limit_level {
            continue;
        }
        if !ea_field_is_legal_for(op, pat) {
            continue;
        }
        stream.seek(start_offset + 2);
        if let Ok((mnemonic, operands, target_addr)) =
            parse_operands(op, pat, stream, inst_pc, cpu_limit)
        {
            let raw = stream.data[start_offset..stream.offset].to_vec();
            return Ok((
                inst_pc,
                DecodeResult::Instruction(DecodedInstruction {
                    address: inst_pc,
                    raw_bytes: raw,
                    mnemonic,
                    operands,
                    target_address: target_addr,
                }),
            ));
        }
    }

    stream.seek(start_offset + 2);
    let raw = stream.data[start_offset..stream.offset].to_vec();
    Ok((
        inst_pc,
        DecodeResult::DataWord(DataWordInstruction {
            address: inst_pc,
            raw_bytes: raw,
            val: op,
        }),
    ))
}

fn parse_operands(
    op: u16,
    pat: &m68k_core::opcodes::OpcodePattern,
    stream: &mut InstructionStream,
    inst_pc: u32,
    cpu: &str,
) -> Result<(String, Vec<DecodedOperand>, Option<u32>), String> {
    let parser = pat.parser;
    let name = pat.mnemonic.to_lowercase();
    let mut operands: Vec<DecodedOperand> = Vec::new();
    let mut target_addr: Option<u32> = None;

    match parser {
        ParserType::None => Ok((name, operands, target_addr)),
        ParserType::Move => {
            let size_code = ((op >> 12) & 0x3) as u8;
            let size = match size_code {
                1 => "b",
                3 => "w",
                2 => "l",
                _ => return Err("invalid size code".into()),
            };
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_mode = ((op >> 6) & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            // The destination is written, so PC-relative and immediate
            // forms (mode 7, registers 2-4) are not encodings of MOVE.
            if dst_mode == 7 && dst_reg > 1 {
                return Err("MOVE to a non-alterable destination".into());
            }
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("move.{}", size), operands, target_addr))
        }
        ParserType::Movea => {
            let size_code = ((op >> 12) & 0x3) as u8;
            let size = if size_code == 3 { "w" } else { "l" };
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::AddrReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("movea.{}", size), operands, target_addr))
        }
        ParserType::Moveq => {
            let data = (op & 0xFF) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let val = sign_extend_8(data);
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                val as u64 & 0xFFFFFFFF,
                "q".into(),
            )));
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(dst_reg)));
            Ok(("moveq".into(), operands, target_addr))
        }
        ParserType::MovemRm => {
            let size = if ((op >> 6) & 1) == 1 { "l" } else { "w" };
            let mode = ((op >> 3) & 0x7) as u8;
            let _reg = (op & 0x7) as u8;
            let mask = stream.read_word()?;
            // An empty list is not an instruction any assembler emits, and
            // registers-to-memory has no postincrement form.
            if mask == 0 || mode == 3 {
                return Err("MOVEM with an empty list or (An)+ destination".into());
            }
            let is_predec = mode == 4;
            let display_mask = if is_predec {
                let mut m = 0u16;
                for i in 0..16 {
                    if mask & (1 << i) != 0 {
                        m |= 1 << (15 - i);
                    }
                }
                m
            } else {
                mask
            };
            let regs = format_movem_list(display_mask);
            let ea = decode_ea(mode, _reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::special(regs));
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("movem.{}", size), operands, target_addr))
        }
        ParserType::MovemMr => {
            let size = if ((op >> 6) & 1) == 1 { "l" } else { "w" };
            let mode = ((op >> 3) & 0x7) as u8;
            let _reg = (op & 0x7) as u8;
            let mask = stream.read_word()?;
            // Memory-to-registers has no predecrement form.
            if mask == 0 || mode == 4 {
                return Err("MOVEM with an empty list or -(An) source".into());
            }
            let regs = format_movem_list(mask);
            let ea = decode_ea(mode, _reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            operands.push(DecodedOperand::special(regs));
            Ok((format!("movem.{}", size), operands, target_addr))
        }
        ParserType::EaReg => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            if src_mode == 1 && size == "b" {
                return Err("byte access to an address register".into());
            }
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Lpstop => {
            // LPSTOP #sr (68060): opword 0xF800, then a fixed 0x01C0
            // extension word, then the 16-bit status-register value.
            let ext = stream.read_word()?;
            if ext != 0x01C0 {
                return Err("invalid LPSTOP extension word".into());
            }
            let sr = stream.read_word()?;
            operands.push(DecodedOperand::special(format!("#${:x}", sr)));
            Ok((name, operands, target_addr))
        }
        ParserType::Extb => {
            // EXTB.L Dn (68020+): sign-extend byte to long, always .l.
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(
                (op & 0x7) as u8,
            )));
            Ok(("extb.l".into(), operands, target_addr))
        }
        ParserType::PackUnpk => {
            // PACK/UNPK (68020+) Dy,Dx,#adj or -(Ay),-(Ax),#adj: bit 3
            // selects the predecrement form, Rx is bits 11-9 and Ry bits
            // 2-0, and a 16-bit adjustment word follows the opword.
            let is_memory = (op >> 3) & 1 != 0;
            let rx = ((op >> 9) & 0x7) as u8;
            let ry = (op & 0x7) as u8;
            let adjustment = stream.read_word()?;
            let (src, dst) = if is_memory {
                (EAOperand::PreDec(ry), EAOperand::PreDec(rx))
            } else {
                (EAOperand::DataReg(ry), EAOperand::DataReg(rx))
            };
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            operands.push(DecodedOperand::special(format!("#${:x}", adjustment)));
            Ok((name, operands, target_addr))
        }
        ParserType::AddxSubx => {
            // ADDX/SUBX have their own operand layout, unlike the generic
            // register-to-EA shape: Rx (bits 11-9) is the *destination*,
            // Ry (bits 2-0) the source, and bit 3 (rm) selects the
            // predecrement-memory form `-(Ay),-(Ax)` over the plain
            // `Dy,Dx` register form. Decoding these with the RegEa parser
            // both swapped the operands and rendered the memory form as
            // two registers. verified against reference encodings:
            // `addx.w d0,d1` -> 0xD341, `addx.w -(a0),-(a1)` -> 0xD348.
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let rx = ((op >> 9) & 0x7) as u8;
            let ry = (op & 0x7) as u8;
            let is_memory = (op >> 3) & 1 != 0;
            let (src, dst) = if is_memory {
                (EAOperand::PreDec(ry), EAOperand::PreDec(rx))
            } else {
                (EAOperand::DataReg(ry), EAOperand::DataReg(rx))
            };
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::RegEa => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let src_reg = ((op >> 9) & 0x7) as u8;
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let src = EAOperand::DataReg(src_reg);
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Adda => {
            // The size bit must reach the rendered mnemonic: ADDA.W and
            // ADDA.L differ only in opword bit 8, so emitting a bare
            // "adda" made both print identically and reassemble as .w.
            let size_code = ((op >> 8) & 0x1) as u8;
            let size = if size_code == 0 { "w" } else { "l" };
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::AddrReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::ImmEa => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let imm = read_immediate(size, stream)?;
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(imm));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Quick => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let data = ((op >> 9) & 0x7) as u8;
            let val = if data == 0 { 8 } else { data as u64 };
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                val,
                if size == "l" { "q" } else { size }.into(),
            )));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::SingleEa => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let size = pat.fixed_size.unwrap_or("w");
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Branch => {
            let cc = ((op >> 8) & 0xF) as usize;
            let cc_name = if cc == 0 {
                "bra"
            } else if cc == 1 {
                "bsr"
            } else {
                &format!("b{}", CONDITION_CODES[cc])
            };
            let disp = (op & 0xFF) as i8;
            // The displacement form has to be carried into the mnemonic as
            // a size suffix. Without it the assembler can't tell which of
            // the three encodings to rebuild, and since an unsuffixed
            // branch now assembles to the word form (matching Motorola
            // assemblers without optimization), a short branch would come
            // back two bytes longer than it went in.
            let (target, suffix) = if disp == 0 {
                let ext_pc = stream.current_pc();
                let d16 = sign_extend_16(stream.read_word()?);
                ((ext_pc as i32).wrapping_add(d16) as u32, "w")
            } else if disp == -1 {
                // The 32-bit displacement is a 68020 addition; before it,
                // $FF is an odd 8-bit displacement, so this word is no
                // valid branch at all.
                if cpu_level(cpu) < 2 {
                    return Err("Bcc.L requires a 68020".into());
                }
                let ext_pc = stream.current_pc();
                let d32 = stream.read_long()? as i32;
                ((ext_pc as i32).wrapping_add(d32) as u32, "l")
            } else {
                let ext_pc = stream.current_pc();
                ((ext_pc as i32).wrapping_add(disp as i32) as u32, "s")
            };
            // A branch to an odd address is an address error, not a
            // destination a compiler or programmer ever encoded.
            if !target.is_multiple_of(2) {
                return Err("branch to an odd address".into());
            }
            target_addr = Some(target);
            operands.push(DecodedOperand::from_ea(EAOperand::AbsoluteLong(target)));
            Ok((format!("{}.{}", cc_name, suffix), operands, target_addr))
        }
        ParserType::Dbcc => {
            let cc = ((op >> 8) & 0xF) as usize;
            let cc_name = if cc == 1 {
                "dbra"
            } else {
                &format!("db{}", CONDITION_CODES[cc])
            };
            let reg = (op & 0x7) as u8;
            let ext_pc = stream.current_pc();
            let disp = sign_extend_16(stream.read_word()?);
            let target = (ext_pc as i32).wrapping_add(disp) as u32;
            if !target.is_multiple_of(2) {
                return Err("branch to an odd address".into());
            }
            target_addr = Some(target);
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(reg)));
            operands.push(DecodedOperand::from_ea(EAOperand::AbsoluteLong(target)));
            Ok((cc_name.into(), operands, target_addr))
        }
        ParserType::Scc => {
            let cc = ((op >> 8) & 0xF) as usize;
            let cc_name = if cc == 1 {
                "sf"
            } else {
                &format!("s{}", CONDITION_CODES[cc])
            };
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((cc_name.into(), operands, target_addr))
        }
        ParserType::BitReg => {
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let src_reg = ((op >> 9) & 0x7) as u8;
            let src = EAOperand::DataReg(src_reg);
            let size = if dst_mode == 0 { "l" } else { "b" };
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::BitImm => {
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let bit = stream.read_word()?;
            // The bit number lives in the low byte; a set high byte is
            // data, not an encoding an assembler produces.
            if bit & 0xFF00 != 0 {
                return Err("bit number with a non-zero high byte".into());
            }
            let size = if dst_mode == 0 { "l" } else { "b" };
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                bit as u64,
                "b".into(),
            )));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::ShiftReg => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let count_type = ((op >> 5) & 0x1) as u8;
            if count_type == 1 {
                let reg = ((op >> 9) & 0x7) as u8;
                let dst_reg = (op & 0x7) as u8;
                return Ok((
                    format!("{}.{}", name, size),
                    vec![
                        DecodedOperand::from_ea(EAOperand::DataReg(reg)),
                        DecodedOperand::from_ea(EAOperand::DataReg(dst_reg)),
                    ],
                    target_addr,
                ));
            }
            let count = ((op >> 9) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            if count == 0 {
                return Ok((
                    format!("{}.{}", name, size),
                    vec![
                        DecodedOperand::from_ea(EAOperand::Immediate(8, "b".into())),
                        DecodedOperand::from_ea(EAOperand::DataReg(dst_reg)),
                    ],
                    target_addr,
                ));
            }
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                count as u64,
                "b".into(),
            )));
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(dst_reg)));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::ShiftMem => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let size = pat.fixed_size.unwrap_or("w");
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Exg => {
            let mode = ((op >> 3) & 0x1F) as u8;
            let regx = ((op >> 9) & 0x7) as u8;
            let regy = (op & 0x7) as u8;
            match mode {
                0x8 => {
                    operands.push(DecodedOperand::from_ea(EAOperand::DataReg(regx)));
                    operands.push(DecodedOperand::from_ea(EAOperand::DataReg(regy)));
                }
                0x9 => {
                    operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(regx)));
                    operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(regy)));
                }
                0x11 => {
                    operands.push(DecodedOperand::from_ea(EAOperand::DataReg(regx)));
                    operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(regy)));
                }
                _ => return Err(format!("invalid exg mode: {}", mode)),
            }
            Ok((name, operands, target_addr))
        }
        ParserType::Ext => {
            let size = if (op & 0x40) != 0 { "l" } else { "w" };
            let dst_reg = (op & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(dst_reg)));
            Ok((format!("ext.{}", size), operands, target_addr))
        }
        ParserType::Link => {
            let reg = (op & 0x7) as u8;
            let disp = sign_extend_16(stream.read_word()?);
            operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(reg)));
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                disp as u64 & 0xFFFFFFFF,
                "w".into(),
            )));
            Ok((name, operands, target_addr))
        }
        ParserType::LinkLong => {
            let reg = (op & 0x7) as u8;
            let hi = stream.read_word()? as u32;
            let lo = stream.read_word()? as u32;
            let disp = (hi << 16) | lo;
            operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(reg)));
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                disp as u64,
                "q".into(),
            )));
            Ok((format!("{}.l", name), operands, target_addr))
        }
        ParserType::Unlk => {
            let reg = (op & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(reg)));
            Ok((name, operands, target_addr))
        }
        ParserType::Trap => {
            let vec = (op & 0xF) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                vec as u64,
                "b".into(),
            )));
            Ok((name, operands, target_addr))
        }
        ParserType::Swap => {
            let reg = (op & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(reg)));
            Ok((name, operands, target_addr))
        }
        ParserType::Chk => {
            // Size comes from the matched pattern (bits 8-7: 11 = word,
            // 10 = long), not assumed to be word — CHK.L is a distinct
            // encoding, not a suffix on the same opcode.
            let size = pat.fixed_size.unwrap_or("w");
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Lea => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "l", stream, inst_pc, cpu)?;
            let dst = EAOperand::AddrReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::AbcdSbcd => {
            // Ry (bits 2-0) is the source and Rx (bits 11-9) the
            // destination, so they must be emitted in that order — the
            // previous code printed Rx first, reversing every ABCD/SBCD.
            // The memory form (bit 3 set) is *predecrement*, not
            // postincrement. verified against reference encodings:
            // `abcd -(a0),-(a1)` -> 0xC308, `abcd d0,d1` -> 0xC300.
            let is_memory = (op >> 3) & 1 != 0;
            let rx = ((op >> 9) & 0x7) as u8;
            let ry = (op & 0x7) as u8;
            let (src, dst) = if is_memory {
                (EAOperand::PreDec(ry), EAOperand::PreDec(rx))
            } else {
                (EAOperand::DataReg(ry), EAOperand::DataReg(rx))
            };
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::MoveToCcr => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::special("ccr"));
            Ok(("move.w".into(), operands, target_addr))
        }
        ParserType::MoveFromCcr => {
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let dst = decode_ea(dst_mode, dst_reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::special("ccr"));
            operands.push(DecodedOperand::from_ea(dst));
            Ok(("move.w".into(), operands, target_addr))
        }
        ParserType::MoveFromSr => {
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let dst = decode_ea(dst_mode, dst_reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::special("sr"));
            operands.push(DecodedOperand::from_ea(dst));
            Ok(("move.w".into(), operands, target_addr))
        }
        ParserType::MoveToSr => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::special("sr"));
            Ok(("move.w".into(), operands, target_addr))
        }
        ParserType::ImmCcr => {
            let imm = stream.read_word()?;
            // A byte immediate: the high byte of its word must be zero.
            if imm & 0xFF00 != 0 {
                return Err("reserved bits set in the CCR immediate".into());
            }
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                imm as u64,
                "w".into(),
            )));
            operands.push(DecodedOperand::special("ccr"));
            Ok((name, operands, target_addr))
        }
        ParserType::ImmSr => {
            let imm = stream.read_word()?;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                imm as u64,
                "w".into(),
            )));
            operands.push(DecodedOperand::special("sr"));
            Ok((name, operands, target_addr))
        }
        ParserType::Tst => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            // 68000/68010: data alterable only. 68020+ adds An (word and
            // long), PC-relative and immediate (PRM TST).
            let wide = mode == 1 || (mode == 7 && reg >= 2);
            if wide && (m68k_core::addressing::cpu_level(cpu) < 2 || (mode == 1 && size == "b")) {
                return Err("addressing mode not allowed for TST on this CPU".into());
            }
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Jsr => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Jmp => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "w", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Pea => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "l", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Clr => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Neg => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Negx => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Not => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Nbcd => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Tas => {
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Nop
        | ParserType::Rts
        | ParserType::Rte
        | ParserType::Rtr
        | ParserType::Trapv
        | ParserType::Illegal
        | ParserType::Reset => Ok((name, operands, target_addr)),
        ParserType::Stop => {
            let imm = stream.read_word()?;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                imm as u64,
                "w".into(),
            )));
            Ok((name, operands, target_addr))
        }
        ParserType::MoveUsp => {
            // Bit 3 clear (0x4E60) is An -> USP, set (0x4E68) is USP -> An;
            // the two were rendered the wrong way round, so a roundtrip
            // turned `move a0,usp` into `move usp,a0` and back into the
            // opposite opcode. verified against reference encodings.
            let usp_to_reg = (op >> 3) & 1 != 0;
            let reg = (op & 0x7) as u8;
            if usp_to_reg {
                operands.push(DecodedOperand::special("usp"));
                operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(reg)));
            } else {
                operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(reg)));
                operands.push(DecodedOperand::special("usp"));
            }
            Ok((name, operands, target_addr))
        }
        ParserType::Cmpa => {
            // Same size-suffix requirement as Adda above: CMPA.W and
            // CMPA.L are distinguished only by opword bit 8.
            let size_code = ((op >> 8) & 0x1) as u8;
            let size = if size_code == 0 { "w" } else { "l" };
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::AddrReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Cmpi => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let imm = read_immediate(size, stream)?;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let dst = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(imm));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Cmpm => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::PostInc(src_reg)));
            operands.push(DecodedOperand::from_ea(EAOperand::PostInc(dst_reg)));
            Ok((format!("cmpm.{}", size), operands, target_addr))
        }
        ParserType::Cmp => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            if src_mode == 1 && size == "b" {
                return Err("byte access to an address register".into());
            }
            let src = decode_ea(src_mode, src_reg, size, stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            // The size has to reach the output: a bare `cmp` reassembles at
            // the default word size, so `cmp.l (a0),d0` (b090) came back as
            // `cmp.w` (b050) — a real instruction, silently the wrong one.
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Muls => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::Mulu => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::Divs => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::Divu => {
            let src_mode = ((op >> 3) & 0x7) as u8;
            let src_reg = (op & 0x7) as u8;
            let dst_reg = ((op >> 9) & 0x7) as u8;
            let src = decode_ea(src_mode, src_reg, "w", stream, inst_pc, cpu)?;
            let dst = EAOperand::DataReg(dst_reg);
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((name, operands, target_addr))
        }
        ParserType::Eor => {
            let size_code = ((op >> 6) & 0x3) as u8;
            if size_code >= 3 {
                return Err("invalid size code".into());
            }
            let size = ["b", "w", "l"][size_code as usize];
            let src_reg = ((op >> 9) & 0x7) as u8;
            let dst_mode = ((op >> 3) & 0x7) as u8;
            let dst_reg = (op & 0x7) as u8;
            let src = EAOperand::DataReg(src_reg);
            let dst = decode_ea(dst_mode, dst_reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(src));
            operands.push(DecodedOperand::from_ea(dst));
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Rtd => {
            let imm = stream.read_word()?;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                imm as u64,
                "w".into(),
            )));
            Ok((name, operands, target_addr))
        }
        ParserType::Bkpt => {
            let vec = (op & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::Immediate(
                vec as u64,
                "w".into(),
            )));
            Ok((name, operands, target_addr))
        }
        ParserType::MulLong => {
            // MULU.L/MULS.L (68020+): ext word bit 11 = signed,
            // bit 10 = 64-bit (Dh:Dl) form, bits 14-12 = Dq, bits 2-0 = Dr.
            let ext = stream.read_word()?;
            // Reserved bits must be zero, or this is no MUL.L. (Dh is
            // unused, not reserved, without a 64-bit result.)
            if ext & 0x83F8 != 0 {
                return Err("reserved bits set in the MUL.L extension word".into());
            }
            let dq = (ext >> 12) & 0x7;
            let signed = (ext >> 11) & 1 != 0;
            let is_64 = (ext >> 10) & 1 != 0;
            let dr = ext & 0x7;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "l", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            operands.push(DecodedOperand::special(if is_64 {
                format!("d{}:d{}", dr, dq)
            } else {
                format!("d{}", dq)
            }));
            Ok((
                if signed { "muls.l" } else { "mulu.l" }.into(),
                operands,
                target_addr,
            ))
        }
        ParserType::DivLong => {
            // DIVU.L/DIVS.L/DIVUL.L/DIVSL.L (68020+). Same extension-word
            // layout as MUL.L, but DIVxL (the 32-bit-dividend form with a
            // separate remainder register) has no flag of its own: it is
            // the case where the 64-bit bit is clear yet Dr != Dq. With
            // both bits clear and Dr == Dq it's a plain DIVx.L.
            let ext = stream.read_word()?;
            // Reserved bits must be zero, or this is no DIV.L.
            if ext & 0x83F8 != 0 {
                return Err("reserved bits set in the DIV.L extension word".into());
            }
            let dq = (ext >> 12) & 0x7;
            let signed = (ext >> 11) & 1 != 0;
            let is_64 = (ext >> 10) & 1 != 0;
            let dr = ext & 0x7;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "l", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            let mnemonic = if is_64 {
                operands.push(DecodedOperand::special(format!("d{}:d{}", dr, dq)));
                if signed { "divs.l" } else { "divu.l" }
            } else if dr != dq {
                operands.push(DecodedOperand::special(format!("d{}:d{}", dr, dq)));
                if signed { "divsl.l" } else { "divul.l" }
            } else {
                operands.push(DecodedOperand::special(format!("d{}", dq)));
                if signed { "divs.l" } else { "divu.l" }
            };
            Ok((mnemonic.into(), operands, target_addr))
        }
        ParserType::Moves => {
            // MOVES (68010+): size in opword bits 7-6 (0/1/2 = b/w/l),
            // ext word bit 15 selects An vs Dn, bits 14-12 the register
            // number, bit 11 the direction (1 = register -> memory).
            let size = match (op >> 6) & 0x3 {
                0 => "b",
                1 => "w",
                2 => "l",
                _ => return Err("invalid size for MOVES".into()),
            };
            let ext = stream.read_word()?;
            // Reserved bits must be zero, or this is no MOVES.
            if ext & 0x07FF != 0 {
                return Err("reserved bits set in the MOVES extension word".into());
            }
            let is_addr = (ext >> 15) & 1 != 0;
            let regnum = (ext >> 12) & 0x7;
            let to_memory = (ext >> 11) & 1 != 0;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            let reg_text = if is_addr {
                format!("a{}", regnum)
            } else {
                format!("d{}", regnum)
            };
            if to_memory {
                operands.push(DecodedOperand::special(reg_text));
                operands.push(DecodedOperand::from_ea(ea));
            } else {
                operands.push(DecodedOperand::from_ea(ea));
                operands.push(DecodedOperand::special(reg_text));
            }
            Ok((format!("moves.{}", size), operands, target_addr))
        }
        ParserType::Cas => {
            // CAS (68020+): bases 0x0AC0/0x0CC0/0x0EC0 encode b/w/l as
            // bits 10-9 = 1/2/3 (not 0/1/3 like most size fields — 0
            // there is BSET's immediate form, not a CAS size).
            let size = match (op >> 9) & 0x3 {
                1 => "b",
                2 => "w",
                3 => "l",
                _ => return Err("invalid size for CAS".into()),
            };
            let ext = stream.read_word()?;
            // Only Du (bits 8-6) and Dc (bits 2-0) may be set.
            if ext & !0x01C7 != 0 {
                return Err("CAS extension word has reserved bits set".into());
            }
            let du = (ext >> 6) & 0x7;
            let dc = ext & 0x7;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::special(format!("d{}", dc)));
            operands.push(DecodedOperand::special(format!("d{}", du)));
            operands.push(DecodedOperand::from_ea(ea));
            Ok((format!("cas.{}", size), operands, target_addr))
        }
        ParserType::Cas2 => {
            // Two extension words, each: Rn type (bit 15) and number
            // (14-12), Du (8-6), Dc (2-0); every other bit is zero.
            let size = if op & 0x0200 != 0 { "l" } else { "w" };
            let ext1 = stream.read_word()?;
            let ext2 = stream.read_word()?;
            if (ext1 | ext2) & 0x0E38 != 0 {
                return Err("CAS2 extension word has reserved bits set".into());
            }
            let rn = |e: u16| {
                let kind = if e & 0x8000 != 0 { 'a' } else { 'd' };
                format!("({kind}{})", (e >> 12) & 0x7)
            };
            operands.push(DecodedOperand::special(format!(
                "d{}:d{}",
                ext1 & 7,
                ext2 & 7
            )));
            operands.push(DecodedOperand::special(format!(
                "d{}:d{}",
                (ext1 >> 6) & 7,
                (ext2 >> 6) & 7
            )));
            operands.push(DecodedOperand::special(format!(
                "{}:{}",
                rn(ext1),
                rn(ext2)
            )));
            Ok((format!("cas2.{size}"), operands, target_addr))
        }
        ParserType::Chk2Cmp2 => {
            // CHK2/CMP2 (68020+): size in opword bits 10-9, ext word
            // bit 15 = An vs Dn, bits 14-12 = register, bit 11 selects
            // CHK2 (1) over CMP2 (0).
            let size = match (op >> 9) & 0x3 {
                0 => "b",
                1 => "w",
                2 => "l",
                _ => return Err("invalid size for CHK2/CMP2".into()),
            };
            let ext = stream.read_word()?;
            // Reserved bits must be zero, or this is no CHK2/CMP2.
            if ext & 0x07FF != 0 {
                return Err("reserved bits set in the CHK2/CMP2 extension word".into());
            }
            let is_addr = (ext >> 15) & 1 != 0;
            let regnum = (ext >> 12) & 0x7;
            let is_chk2 = (ext >> 11) & 1 != 0;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, size, stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            operands.push(DecodedOperand::special(if is_addr {
                format!("a{}", regnum)
            } else {
                format!("d{}", regnum)
            }));
            Ok((
                format!("{}.{}", if is_chk2 { "chk2" } else { "cmp2" }, size),
                operands,
                target_addr,
            ))
        }
        ParserType::Trapcc => {
            // TRAPcc (68020+): 0x50F8 | (cc << 8), opword bits 2-0 select
            // the operand form (2 = word immediate, 3 = long, 4 = none).
            let cc = ((op >> 8) & 0xF) as usize;
            let cc_name = if cc == 1 {
                "trapf".to_string()
            } else {
                format!("trap{}", CONDITION_CODES[cc])
            };
            match op & 0x7 {
                2 => {
                    let imm = stream.read_word()?;
                    operands.push(DecodedOperand::special(format!("#${:x}", imm)));
                    Ok((format!("{}.w", cc_name), operands, target_addr))
                }
                3 => {
                    let imm = stream.read_long()?;
                    operands.push(DecodedOperand::special(format!("#${:x}", imm)));
                    Ok((format!("{}.l", cc_name), operands, target_addr))
                }
                4 => Ok((cc_name, operands, target_addr)),
                _ => Err("invalid TRAPcc operand mode".into()),
            }
        }
        ParserType::Rtm => {
            // RTM (68020): 0x06C0 | reg, bit 3 selects An over Dn.
            let is_addr = (op >> 3) & 1 != 0;
            let regnum = op & 0x7;
            operands.push(DecodedOperand::special(if is_addr {
                format!("a{}", regnum)
            } else {
                format!("d{}", regnum)
            }));
            Ok((name, operands, target_addr))
        }
        ParserType::Callm => {
            // CALLM (68020): 0x06C0 | ea, followed by a word whose *low*
            // byte holds the argument count; bits 15-8 are reserved.
            //
            // This previously read bits 15-8, matching an encoder that
            // wrote them there. Both sides being wrong in the same way is
            // why the roundtrip test passed: it only proves the two agree
            // with each other, not with the hardware. The reference
            // assembler settles it — `callm #4,(a0)` = `06d0 0004`.
            let ext = stream.read_word()?;
            // Reserved bits must be zero, or this is no CALLM.
            if ext & 0xFF00 != 0 {
                return Err("reserved bits set in the CALLM extension word".into());
            }
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::special(format!("#${:x}", ext & 0xFF)));
            operands.push(DecodedOperand::from_ea(ea));
            Ok((name, operands, target_addr))
        }
        ParserType::Move16 => {
            // MOVE16 (68040+), postincrement-pair form: 0xF620 | Ax,
            // followed by a word whose bits 14-12 hold Ay.
            let ax = (op & 0x7) as u8;
            if op & 0x20 != 0 {
                if op & 0x18 != 0 {
                    return Err("invalid MOVE16 opword".into());
                }
                // Extension word: 1, Ay in bits 14-12, the rest zero.
                let ext = stream.read_word()?;
                if ext & 0x8FFF != 0x8000 {
                    return Err("invalid MOVE16 extension word".into());
                }
                let ay = ((ext >> 12) & 0x7) as u8;
                operands.push(DecodedOperand::from_ea(EAOperand::PostInc(ax)));
                operands.push(DecodedOperand::from_ea(EAOperand::PostInc(ay)));
            } else {
                // Opmode (bits 4-3): 00 (Ay)+,abs  01 abs,(Ay)+
                // 10 (Ay),abs  11 abs,(Ay).
                let abs = EAOperand::AbsoluteLong(stream.read_long()?);
                let reg = if op & 0x10 != 0 {
                    EAOperand::AddrIndirect(ax)
                } else {
                    EAOperand::PostInc(ax)
                };
                let (src, dst) = if op & 0x08 != 0 {
                    (abs, reg)
                } else {
                    (reg, abs)
                };
                operands.push(DecodedOperand::from_ea(src));
                operands.push(DecodedOperand::from_ea(dst));
            }
            Ok((name, operands, target_addr))
        }
        ParserType::PSaveRestore => {
            // PSAVE (0xF100) / PRESTORE (0xF140), 68851 state.
            // Bit 6 distinguishes the two.
            let is_restore = (op >> 6) & 1 != 0;
            let mode = ((op >> 3) & 0x7) as u8;
            let reg = (op & 0x7) as u8;
            use m68k_core::ea_categories::ea;
            let allowed = if is_restore {
                ea::CONTROL | ea::APOSTINC
            } else {
                ea::CONTROL_ALT | ea::APREDEC
            };
            if !m68k_core::ea_categories::ea_matches(mode, reg, allowed) {
                return Err("addressing mode not allowed for PSAVE/PRESTORE".into());
            }
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((
                if is_restore { "prestore" } else { "psave" }.into(),
                operands,
                target_addr,
            ))
        }
        ParserType::MovecFromCr => {
            let ext = stream.read_word()?;
            let cr = ext & 0xFFF;
            let reg = ((ext >> 12) & 0x7) as u8;
            let is_addr_reg = (ext >> 15) & 1 != 0;
            check_movec_cpu(cr, cpu)?;
            let cr_name = control_reg_name(cr)?;
            operands.push(DecodedOperand::special(cr_name));
            operands.push(DecodedOperand::from_ea(if is_addr_reg {
                EAOperand::AddrReg(reg)
            } else {
                EAOperand::DataReg(reg)
            }));
            Ok((name, operands, target_addr))
        }
        ParserType::MovecToCr => {
            let ext = stream.read_word()?;
            let cr = ext & 0xFFF;
            let reg = ((ext >> 12) & 0x7) as u8;
            let is_addr_reg = (ext >> 15) & 1 != 0;
            check_movec_cpu(cr, cpu)?;
            let cr_name = control_reg_name(cr)?;
            operands.push(DecodedOperand::from_ea(if is_addr_reg {
                EAOperand::AddrReg(reg)
            } else {
                EAOperand::DataReg(reg)
            }));
            operands.push(DecodedOperand::special(cr_name));
            Ok((name, operands, target_addr))
        }
        ParserType::Movep => {
            // Opmode field (bits 7-6): 00=word mem->reg, 01=long mem->reg,
            // 10=word reg->mem, 11=long reg->mem (bit 7 = direction, bit 6 =
            // size) - matches enc_movep's op_mode 4/5/6/7 encoding.
            let opmode = (op >> 6) & 0x3;
            let to_mem = opmode & 0x2 != 0;
            let size = if opmode & 0x1 != 0 { "l" } else { "w" };
            let reg = ((op >> 9) & 0x7) as u8;
            let addr_reg = (op & 0x7) as u8;
            // MOVEP's displacement is a full 16-bit word, not a byte:
            // `sign_extend_8` threw away the high half, so `0d0a 1234`
            // decoded as `movep.w $34(a2),d6` — a different address.
            let disp = sign_extend_16(stream.read_word()?);
            let dreg = DecodedOperand::from_ea(EAOperand::DataReg(reg));
            // Rendered with an explicit displacement even when it is zero.
            // `AddrDisp` formats `0(a2)` as `(a2)`, which is right for the
            // ordinary indirect mode but not here: MOVEP has no such mode,
            // so the shortened form does not reassemble.
            // Negative displacements are printed in decimal: the reference
            // rejects `$fffe(a2)` as out of range for a signed 16-bit
            // field but takes `-2(a2)`, which encodes to the same bytes.
            let mem = DecodedOperand::special(if disp < 0 {
                format!("{}(a{})", disp, addr_reg)
            } else {
                format!("${:x}(a{})", disp, addr_reg)
            });
            if to_mem {
                operands.push(dreg);
                operands.push(mem);
            } else {
                operands.push(mem);
                operands.push(dreg);
            }
            Ok((format!("{}.{}", name, size), operands, target_addr))
        }
        ParserType::Bitfield => {
            // The bitfield extension word precedes any EA extension words
            // (e.g. an absolute address or displacement) — verified against
            // reference output, and matches how the assembler's
            // encoder orders them (opword, ext, then EA extension words).
            let ext = stream.read_word()?;
            let ea_mode = ((op >> 3) & 0x7) as u8;
            let ea_reg = (op & 0x7) as u8;
            let sub = (op >> 8) & 0x7;
            // Dn or a control mode; the modifying forms (BFCHG/BFCLR/BFSET,
            // even sub-opcodes from 2 on, and BFINS, 7) cannot write
            // PC-relative.
            let category = if matches!(sub, 2 | 4 | 6 | 7) {
                m68k_core::ea_categories::ea::DREG | m68k_core::ea_categories::ea::CONTROL_ALT
            } else {
                m68k_core::ea_categories::ea::DREG | m68k_core::ea_categories::ea::CONTROL
            };
            if !m68k_core::ea_categories::ea_matches(ea_mode, ea_reg, category) {
                return Err("addressing mode not allowed for a bitfield".into());
            }
            let ea = decode_ea(ea_mode, ea_reg, "b", stream, inst_pc, cpu)?;

            // Bit 15 is reserved; bits 14-12 name a register only for the
            // forms that have one (BFEXTU/BFEXTS/BFFFO/BFINS, odd sub-opcodes).
            let reg_bits = if sub % 2 == 1 { 0x8000 } else { 0xF000 };
            // An offset or width in Dn leaves the upper bits of its field.
            let field_bits = (if ext & 0x0800 != 0 { 0x0600 } else { 0 })
                | (if ext & 0x0020 != 0 { 0x0018 } else { 0 });
            if ext & (reg_bits | field_bits) != 0 {
                return Err("reserved bits set in the bitfield extension word".into());
            }
            let (mnemonic, has_dst_reg, dst_reg_is_source) = match sub {
                0 => ("bftst", false, false),
                1 => ("bfextu", true, false),
                2 => ("bfchg", false, false),
                3 => ("bfexts", true, false),
                4 => ("bfclr", false, false),
                5 => ("bfffo", true, false),
                6 => ("bfset", false, false),
                7 => ("bfins", true, true),
                _ => unreachable!("3-bit field"),
            };

            let offset_str = if (ext & 0x0800) != 0 {
                format!("d{}", (ext >> 6) & 0x7)
            } else {
                format!("{}", (ext >> 6) & 0x1F)
            };
            let width_str = if (ext & 0x0020) != 0 {
                format!("d{}", ext & 0x7)
            } else {
                let w = ext & 0x1F;
                format!("{}", if w == 0 { 32 } else { w })
            };
            let empty_labels = HashMap::new();
            let bitfield_operand = format!(
                "{}{{{}:{}}}",
                ea.format(&empty_labels),
                offset_str,
                width_str
            );

            if has_dst_reg {
                let reg = ((ext >> 12) & 0x7) as u8;
                if dst_reg_is_source {
                    operands.push(DecodedOperand::from_ea(EAOperand::DataReg(reg)));
                    operands.push(DecodedOperand::special(bitfield_operand));
                } else {
                    operands.push(DecodedOperand::special(bitfield_operand));
                    operands.push(DecodedOperand::from_ea(EAOperand::DataReg(reg)));
                }
            } else {
                operands.push(DecodedOperand::special(bitfield_operand));
            }

            Ok((mnemonic.into(), operands, target_addr))
        }
        ParserType::Plpa => {
            // PLPAR/PLPAW take a single `(An)`; the mnemonic already
            // encodes the direction, so only the register is read here.
            let reg = (op & 0x7) as u8;
            operands.push(DecodedOperand::from_ea(EAOperand::AddrIndirect(reg)));
            Ok((pat.mnemonic.to_lowercase(), operands, target_addr))
        }
        ParserType::PflushFamily040 => {
            let opmode = (op >> 3) & 0x3;
            let reg = (op & 0x7) as u8;
            let mnemonic = match opmode {
                0b00 => "pflushn",
                0b01 => "pflush",
                0b10 => "pflushan",
                0b11 => "pflusha",
                _ => unreachable!("2-bit field"),
            };
            if opmode <= 0b01 {
                operands.push(DecodedOperand::from_ea(EAOperand::AddrIndirect(reg)));
            }
            Ok((mnemonic.into(), operands, target_addr))
        }
        ParserType::PmmuCond => decode_pmmu_cond(op, stream, inst_pc, cpu),
        ParserType::Pmove => {
            let on_68851 = cpu_level(cpu) == 2;
            let ext = stream.read_word()?;
            let group_prefix = (ext >> 13) & 0x7;

            match group_prefix {
                0b001 => {
                    // Three PFLUSH forms, told apart by the extension
                    // word's mode field (bits 12-10):
                    //   001  PFLUSHA          — no EA, no FC/mask
                    //   100  PFLUSH #fc,#mask — no EA
                    //   110  PFLUSH #fc,#mask,<ea>
                    //
                    // Mode 100 used to fall into the three-operand branch,
                    // which read an EA field the opword doesn't have:
                    // `PFLUSH #0,#0` (F000 3010) disassembled to
                    // `pflush #0,#0,d0` — an invented operand that then
                    // failed to reassemble.
                    //
                    // Verified against reference encodings: `pflusha` ->
                    // F000 2400, `pflush #0,#0` -> F000 3010,
                    // `pflush #3,#7` -> F000 30F3,
                    // `pflush #2,#4,(a0)` -> F010 3892.
                    //
                    // Mode 000 is PLOADR/PLOADW #fc,<ea>. Anything with
                    // reserved bits set is data: decoded as one of these it
                    // would assemble back to other bytes.
                    //
                    // The 68851 adds PVALID (010, 011), the shared entries
                    // (101, 111) and a fourth mask bit.
                    let mode = (ext >> 10) & 0x7;
                    if on_68851 && (ext == 0x2800 || ext & 0xFFF8 == 0x2C00) {
                        operands.push(if ext == 0x2800 {
                            DecodedOperand::special("val")
                        } else {
                            DecodedOperand::from_ea(EAOperand::AddrReg((ext & 0x7) as u8))
                        });
                        operands.push(DecodedOperand::from_ea(decode_mmu_ea(
                            op, stream, inst_pc, cpu,
                        )?));
                        return Ok(("pvalid".into(), operands, target_addr));
                    }
                    let is_flush = mode & 0b100 != 0;
                    let mask_bits = if on_68851 && is_flush { 0xF } else { 0x7 };
                    let mask = (ext >> 5) & mask_bits;
                    let above_mask = ((ext >> 5) & 0x1F & !mask_bits) >> 3;
                    let (mnemonic, has_ea) = match (mode, above_mask) {
                        // The 68040 has a PFLUSHA of its own (F518).
                        (0b001, 0) if op == 0xF000 && ext == 0x2400 && cpu_level(cpu) < 4 => {
                            return Ok(("pflusha".into(), operands, target_addr));
                        }
                        (0b000, 0b10) if mask == 0 => ("ploadr", true),
                        (0b000, 0b00) if mask == 0 => ("ploadw", true),
                        (0b100, 0) if op == 0xF000 => ("pflush", false),
                        (0b110, 0) => ("pflush", true),
                        (0b101, 0) if on_68851 && op == 0xF000 => ("pflushs", false),
                        (0b111, 0) if on_68851 => ("pflushs", true),
                        _ => return Err("reserved PFLUSH/PLOAD extension word".into()),
                    };
                    operands.push(DecodedOperand::special(mmu_function_code(ext, on_68851)?));
                    if is_flush {
                        operands.push(DecodedOperand::special(format!("#{}", mask)));
                    }
                    if has_ea {
                        operands.push(DecodedOperand::from_ea(decode_mmu_ea(
                            op, stream, inst_pc, cpu,
                        )?));
                    }
                    Ok((mnemonic.into(), operands, target_addr))
                }
                0b100 => {
                    // PTESTR/PTESTW FC,<ea>,#level[,An]. Verified against
                    // reference output for `ptestr #2,(a0),#3`
                    // (F010 8E12), `ptestw #2,(a0),#3` (F010 8C12), and
                    // `ptestr #2,(a0),#3,a1` (F010 8F32).
                    let level = (ext >> 10) & 0x7;
                    let rw = (ext >> 9) & 1;
                    let a_bit = (ext >> 8) & 1;
                    let an = ((ext >> 5) & 0x7) as u8;
                    if (a_bit == 0 && an != 0) || (a_bit == 1 && level == 0) {
                        return Err("reserved PTEST extension word".into());
                    }
                    let mnemonic = if rw == 1 { "ptestr" } else { "ptestw" };

                    let ea = decode_mmu_ea(op, stream, inst_pc, cpu)?;

                    operands.push(DecodedOperand::special(mmu_function_code(ext, on_68851)?));
                    operands.push(DecodedOperand::from_ea(ea));
                    operands.push(DecodedOperand::special(format!("#{}", level)));
                    if a_bit == 1 {
                        operands.push(DecodedOperand::from_ea(EAOperand::AddrReg(an)));
                    }
                    Ok((mnemonic.into(), operands, target_addr))
                }
                0b000 | 0b010 | 0b011 => {
                    // PMOVE <ea>,MRn / PMOVE MRn,<ea>. Verified against
                    // reference output for `pmove tc,(a0)`
                    // (F010 4200) and `pmove (a0),tc` (F010 4000).
                    // Bit 8 is PMOVEFD (68030), bits 4-2 the number of a
                    // breakpoint register (68851).
                    let p_register = (ext >> 10) & 0x7;
                    let rw = (ext >> 9) & 1;
                    let (reg_name, size) = match (group_prefix, p_register) {
                        (0b010, 0b000) => ("tc", "l"),
                        (0b010, 0b010) => ("srp", "q"),
                        (0b010, 0b011) => ("crp", "q"),
                        (0b000, 0b010) if !on_68851 => ("tt0", "l"),
                        (0b000, 0b011) if !on_68851 => ("tt1", "l"),
                        (0b011, 0b000) if on_68851 => ("psr", "w"),
                        (0b011, 0b000) => ("mmusr", "w"),
                        (0b010, 0b001) if on_68851 => ("drp", "q"),
                        (0b010, 0b100) if on_68851 => ("cal", "b"),
                        (0b010, 0b101) if on_68851 => ("val", "b"),
                        (0b010, 0b110) if on_68851 => ("scc", "b"),
                        (0b010, 0b111) if on_68851 => ("ac", "w"),
                        (0b011, 0b001) if on_68851 && rw == 1 => ("pcsr", "w"),
                        (0b011, 0b100) if on_68851 => ("bad", "w"),
                        (0b011, 0b101) if on_68851 => ("bac", "w"),
                        _ => return Err("unknown PMOVE MMU register group".into()),
                    };
                    let numbered = matches!(reg_name, "bad" | "bac");
                    let fd = ext & 0x0100 != 0;
                    if ext & 0x00FF & !(if numbered { 0x1C } else { 0 }) != 0
                        || (fd && (on_68851 || rw == 1 || size == "w"))
                    {
                        return Err("PMOVE extension word with reserved bits".into());
                    }
                    let reg_name = if numbered {
                        format!("{reg_name}{}", (ext >> 2) & 0x7)
                    } else {
                        reg_name.to_string()
                    };

                    let ea = if on_68851 {
                        decode_68851_ea(op, size, rw == 1, stream, inst_pc, cpu)?
                    } else {
                        decode_mmu_ea(op, stream, inst_pc, cpu)?
                    };

                    if rw == 0 {
                        // memory-to-register
                        operands.push(DecodedOperand::from_ea(ea));
                        operands.push(DecodedOperand::special(reg_name));
                    } else {
                        // register-to-memory
                        operands.push(DecodedOperand::special(reg_name));
                        operands.push(DecodedOperand::from_ea(ea));
                    }
                    let mnemonic = if fd { "pmovefd" } else { "pmove" };
                    Ok((mnemonic.into(), operands, target_addr))
                }
                0b101 if on_68851 && ext == 0xA000 => {
                    let ea = decode_68851_ea(op, "q", false, stream, inst_pc, cpu)?;
                    operands.push(DecodedOperand::from_ea(ea));
                    Ok(("pflushr".into(), operands, target_addr))
                }
                _ => Err("unknown MMU extension word group prefix".into()),
            }
        }
        ParserType::CacheOp040 => {
            let scope = (op >> 6) & 0x3;
            let push = (op >> 5) & 1;
            let unit = (op >> 3) & 0x3;
            let reg = (op & 0x7) as u8;

            let mnemonic = match (push, unit) {
                (0, 0b01) => "cinvl",
                (0, 0b10) => "cinvp",
                (0, 0b11) => "cinva",
                (1, 0b01) => "cpushl",
                (1, 0b10) => "cpushp",
                (1, 0b11) => "cpusha",
                _ => return Err("unknown cache operation unit field".into()),
            };

            // Render the cache scope by name (nc/dc/ic/bc) rather than as
            // a bare `#N`, matching how the Motorola manuals
            // write these — and reassembling the output now yields the
            // same bytes either way, since the assembler accepts both.
            operands.push(DecodedOperand::special(
                match scope {
                    0 => "nc",
                    1 => "dc",
                    2 => "ic",
                    _ => "bc",
                }
                .to_string(),
            ));
            if unit != 0b11 {
                operands.push(DecodedOperand::from_ea(EAOperand::AddrIndirect(reg)));
            }
            Ok((mnemonic.into(), operands, target_addr))
        }
        ParserType::Fpu => decode_fpu_cpgen(op, stream, inst_pc, cpu, target_addr),
        ParserType::FpuScc => {
            let cc = fpu_condition_word(stream.read_word()?)?;
            let mnemonic = format!("fs{}", fpu_cc_name(cc)?);
            let ea_mode = ((op >> 3) & 0x7) as u8;
            let ea_reg = (op & 0x7) as u8;
            let ea = decode_ea(ea_mode, ea_reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok((mnemonic, operands, target_addr))
        }
        ParserType::FpuDbcc => {
            let reg = (op & 0x7) as u8;
            let cc = fpu_condition_word(stream.read_word()?)?;
            // Displacement is relative to the PC after the condition word (opword + cc
            // word), not after the opword alone - verified against reference output for
            // `fdbeq d0,$1010` at pc=$1000: pc_after_ext=$1004, disp=$0c, target=$1010.
            let ext_pc = stream.current_pc();
            let disp = sign_extend_16(stream.read_word()?);
            let target = (ext_pc as i32).wrapping_add(disp) as u32;
            target_addr = Some(target);
            let mnemonic = format!("fdb{}", fpu_cc_name(cc)?);
            operands.push(DecodedOperand::from_ea(EAOperand::DataReg(reg)));
            operands.push(DecodedOperand::from_ea(EAOperand::AbsoluteLong(target)));
            Ok((mnemonic, operands, target_addr))
        }
        ParserType::FpuTrapcc => {
            let mode = op & 0x7;
            let cc = fpu_condition_word(stream.read_word()?)?;
            let base_mnemonic = format!("ftrap{}", fpu_cc_name(cc)?);
            let mnemonic = match mode {
                2 => {
                    let val = stream.read_word()?;
                    operands.push(DecodedOperand::special(format!("#${:04x}", val)));
                    format!("{}.w", base_mnemonic)
                }
                3 => {
                    let val = stream.read_long()?;
                    operands.push(DecodedOperand::special(format!("#${:08x}", val)));
                    format!("{}.l", base_mnemonic)
                }
                4 => base_mnemonic,
                _ => return Err("unknown FTRAPcc mode".into()),
            };
            Ok((mnemonic, operands, target_addr))
        }
        ParserType::FpuBcc => {
            let size_bit = (op >> 6) & 1;
            // The condition field is six bits; $20-$3F are reserved, and
            // masking to five bits decoded them as valid conditions.
            let cc = op & 0x3F;
            // The 32-bit form needs its suffix, or it reassembles as the
            // 16-bit one, two bytes shorter.
            let suffix = if size_bit == 1 { ".l" } else { "" };
            let mnemonic = format!("fb{}{suffix}", fpu_cc_name(cc)?);
            let ext_pc = stream.current_pc();
            // FNOP is the branch that is never taken, to the next word.
            let rest = &stream.data[stream.offset..];
            if op == 0xF280 && rest.starts_with(&[0, 0]) {
                stream.read_word()?;
                return Ok(("fnop".into(), operands, target_addr));
            }
            let target = if size_bit == 1 {
                let d32 = stream.read_long()? as i32;
                (ext_pc as i32).wrapping_add(d32) as u32
            } else {
                let d16 = sign_extend_16(stream.read_word()?);
                (ext_pc as i32).wrapping_add(d16) as u32
            };
            target_addr = Some(target);
            operands.push(DecodedOperand::from_ea(EAOperand::AbsoluteLong(target)));
            Ok((mnemonic, operands, target_addr))
        }
        ParserType::FpuSave => {
            let ea_mode = ((op >> 3) & 0x7) as u8;
            let ea_reg = (op & 0x7) as u8;
            if !m68k_core::ea_categories::ea_matches(
                ea_mode,
                ea_reg,
                m68k_core::ea_categories::ea::CONTROL_ALT | m68k_core::ea_categories::ea::APREDEC,
            ) {
                return Err("addressing mode not allowed for FSAVE".into());
            }
            let ea = decode_ea(ea_mode, ea_reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok(("fsave".into(), operands, target_addr))
        }
        ParserType::FpuRestore => {
            let ea_mode = ((op >> 3) & 0x7) as u8;
            let ea_reg = (op & 0x7) as u8;
            if !m68k_core::ea_categories::ea_matches(
                ea_mode,
                ea_reg,
                m68k_core::ea_categories::ea::CONTROL | m68k_core::ea_categories::ea::APOSTINC,
            ) {
                return Err("addressing mode not allowed for FRESTORE".into());
            }
            let ea = decode_ea(ea_mode, ea_reg, "b", stream, inst_pc, cpu)?;
            operands.push(DecodedOperand::from_ea(ea));
            Ok(("frestore".into(), operands, target_addr))
        }
    }
}

/// PBcc, PDBcc, PScc and PTRAPcc of the 68851.
fn decode_pmmu_cond(
    op: u16,
    stream: &mut InstructionStream,
    inst_pc: u32,
    cpu: &str,
) -> Result<(String, Vec<DecodedOperand>, Option<u32>), String> {
    let condition = |word: u16| {
        m68k_core::opcodes::PMMU_CONDITIONS
            .get(word as usize)
            .map(|c| c.to_lowercase())
            .ok_or_else(|| format!("reserved PMMU condition ${word:04x}"))
    };
    let (mode, reg) = (((op >> 3) & 0x7) as u8, (op & 0x7) as u8);
    if op & 0x80 != 0 {
        let cc = condition(op & 0x3F)?;
        let base = stream.current_pc();
        let (suffix, disp) = if op & 0x40 != 0 {
            (".l", stream.read_long()? as i32)
        } else {
            ("", sign_extend_16(stream.read_word()?))
        };
        let target = base.wrapping_add_signed(disp);
        let operand = DecodedOperand::from_ea(EAOperand::AbsoluteLong(target));
        return Ok((format!("pb{cc}{suffix}"), vec![operand], Some(target)));
    }
    let cc = condition(stream.read_word()?)?;
    match (mode, reg) {
        (1, _) => {
            let base = stream.current_pc();
            let target = base.wrapping_add_signed(sign_extend_16(stream.read_word()?));
            let operands = vec![
                DecodedOperand::from_ea(EAOperand::DataReg(reg)),
                DecodedOperand::from_ea(EAOperand::AbsoluteLong(target)),
            ];
            Ok((format!("pdb{cc}"), operands, Some(target)))
        }
        (7, 2) => {
            let operand = DecodedOperand::special(format!("#${:04x}", stream.read_word()?));
            Ok((format!("ptrap{cc}.w"), vec![operand], None))
        }
        (7, 3) => {
            let operand = DecodedOperand::special(format!("#${:08x}", stream.read_long()?));
            Ok((format!("ptrap{cc}.l"), vec![operand], None))
        }
        (7, 4) => Ok((format!("ptrap{cc}"), Vec::new(), None)),
        (7, 5..) => Err("unknown PTRAPcc mode".into()),
        _ => {
            let ea = decode_ea(mode, reg, "b", stream, inst_pc, cpu)?;
            Ok((format!("ps{cc}"), vec![DecodedOperand::from_ea(ea)], None))
        }
    }
}

/// The operand of a 68851 PMOVE or PFLUSHR: any mode, alterable for a
/// store; a quad word (`q`) fits no register and no immediate.
fn decode_68851_ea(
    op: u16,
    size: &str,
    store: bool,
    stream: &mut InstructionStream,
    inst_pc: u32,
    cpu: &str,
) -> Result<EAOperand, String> {
    let (mode, reg) = (((op >> 3) & 0x7) as u8, (op & 0x7) as u8);
    let quad = size == "q";
    if (quad && (mode < 2 || (mode == 7 && reg == 4))) || (store && mode == 7 && reg > 1) {
        return Err("addressing mode not allowed for this MMU register".into());
    }
    decode_ea(
        mode,
        reg,
        // From An a byte register is loaded through a word access.
        match size {
            "q" => "l",
            "b" if mode == 1 => "w",
            _ => size,
        },
        stream,
        inst_pc,
        cpu,
    )
}

/// The function code operand of an MMU instruction, from the low five bits
/// of its extension word: three bits, four on the 68851.
fn mmu_function_code(ext: u16, on_68851: bool) -> Result<String, String> {
    match ext & 0x1F {
        0b00_000 => Ok("sfc".into()),
        0b00_001 => Ok("dfc".into()),
        fc @ 0b01_000..=0b01_111 => Ok(format!("d{}", fc & 0x7)),
        fc @ 0b10_000..=0b10_111 => Ok(format!("#{}", fc & 0x7)),
        fc @ 0b11_000..=0b11_111 if on_68851 => Ok(format!("#{}", fc & 0xF)),
        _ => Err("reserved MMU function code".into()),
    }
}

/// The operand of an MMU instruction the 68030 has too, which has to be control
/// alterable.
fn decode_mmu_ea(
    op: u16,
    stream: &mut InstructionStream,
    inst_pc: u32,
    cpu: &str,
) -> Result<EAOperand, String> {
    let (mode, reg) = (((op >> 3) & 0x7) as u8, (op & 0x7) as u8);
    if matches!(mode, 0 | 1 | 3 | 4) || (mode == 7 && reg > 1) {
        return Err("MMU operand must be control alterable".into());
    }
    decode_ea(mode, reg, "l", stream, inst_pc, cpu)
}

/// The condition of an FScc/FDBcc/FTRAPcc extension word, whose bits 15-6
/// must be zero: masking them off decoded words the CPU rejects.
fn fpu_condition_word(word: u16) -> Result<u16, String> {
    if word & !0x3F != 0 {
        return Err(format!(
            "FPU condition word ${word:04x} has reserved bits set"
        ));
    }
    Ok(word)
}

/// FPU condition-code mnemonic suffix (lowercase) for a 6-bit (0-31) condition value.
fn fpu_cc_name(cc: u16) -> Result<&'static str, String> {
    if cc > 0x1F {
        return Err(format!("reserved FPU condition ${cc:02x}"));
    }
    Ok(match cc {
        0x00 => "f",
        0x01 => "eq",
        0x02 => "ogt",
        0x03 => "oge",
        0x04 => "olt",
        0x05 => "ole",
        0x06 => "ogl",
        0x07 => "or",
        0x08 => "un",
        0x09 => "ueq",
        0x0A => "ugt",
        0x0B => "uge",
        0x0C => "ult",
        0x0D => "ule",
        0x0E => "ne",
        0x0F => "t",
        0x10 => "sf",
        0x11 => "seq",
        0x12 => "gt",
        0x13 => "ge",
        0x14 => "lt",
        0x15 => "le",
        0x16 => "gl",
        0x17 => "gle",
        0x18 => "ngle",
        0x19 => "ngl",
        0x1A => "nle",
        0x1B => "nlt",
        0x1C => "nge",
        0x1D => "ngt",
        0x1E => "sne",
        0x1F => "st",
        _ => unreachable!("5-bit field"),
    })
}

/// FPU source-format specifier (extension word bits 12-10) to size-suffix character.
fn fpu_fmt_suffix(fmt: u16) -> &'static str {
    match fmt & 0x7 {
        0 => "l",
        1 => "s",
        2 => "x",
        3 => "p",
        4 => "w",
        5 => "d",
        6 => "b",
        _ => "x",
    }
}

/// FPU monadic/dyadic arithmetic opclass/opmode (extension word bits 6-0)
/// to mnemonic. Shares its table with the encoder, in `m68k-core`.
fn fpu_arith_name(cmd: u16) -> Option<&'static str> {
    m68k_core::opcodes::fpu_arith_mnemonic(cmd)
}

/// FTST's opmode: it has no destination register.
const FTST: u16 = 0x3A;

/// "Short" (rounding-precision-forcing) FPU opclass/opmode to mnemonic.
/// Shares its table with the encoder, in `m68k-core`.
/// The 68881/68882 have no such opmodes.
fn fpu_short_name(cmd: u16, cpu: &str) -> Option<&'static str> {
    if cpu_level(cpu) < 4 {
        return None;
    }
    m68k_core::opcodes::fpu_short_mnemonic(cmd)
}

/// FPU control-register mask (extension word bits 12-10) to register-list text,
/// e.g. `fpcr/fpsr/fpiar` for mask 0b111.
fn fpu_ctrl_list_name(mask: u16) -> String {
    let mut parts = Vec::new();
    if mask & 0b100 != 0 {
        parts.push("fpcr");
    }
    if mask & 0b010 != 0 {
        parts.push("fpsr");
    }
    if mask & 0b001 != 0 {
        parts.push("fpiar");
    }
    parts.join("/")
}

/// Reverse an 8-bit FPU register mask (see `enc_fpu::reverse_fp_mask` for the encoder side:
/// the postincrement/control static-list format has FP0 as the MSB, opposite of predecrement).
fn reverse_fp_mask(mask: u8) -> u8 {
    let mut out = 0u8;
    for i in 0..8 {
        if (mask >> i) & 1 != 0 {
            out |= 1 << (7 - i);
        }
    }
    out
}

/// Format an FPU data-register mask (bit N = FPn) as `fp0/fp2-fp4` register-list text.
fn fpu_reg_list_text(mask: u8) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0u8;
    while i < 8 {
        if (mask >> i) & 1 != 0 {
            let start = i;
            let mut end = i;
            while end + 1 < 8 && (mask >> (end + 1)) & 1 != 0 {
                end += 1;
            }
            if end > start {
                parts.push(format!("fp{}-fp{}", start, end));
            } else {
                parts.push(format!("fp{}", start));
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    parts.join("/")
}

/// Decode the FPU cpGEN group (opword base 0xF200): arithmetic, FMOVE, FMOVECR, FSINCOS,
/// and FMOVEM, all dispatched on the extension word's top bits (15-13) and, for the
/// arithmetic/FMOVE cases, the R/M and opclass/opmode fields.
fn decode_fpu_cpgen(
    op: u16,
    stream: &mut InstructionStream,
    inst_pc: u32,
    cpu: &str,
    target_addr: Option<u32>,
) -> Result<(String, Vec<DecodedOperand>, Option<u32>), String> {
    let ext = stream.read_word()?;
    let mut operands: Vec<DecodedOperand> = Vec::new();
    let group = (ext >> 13) & 0x7;
    let ea_mode = ((op >> 3) & 0x7) as u8;
    let ea_reg = (op & 0x7) as u8;

    match group {
        0b110 | 0b111 => {
            // FMOVEM data-register list <-> memory. bit13 (part of `group`) is dr,
            // bits12-11 are list-mode (00/01=predecrement static/dynamic,
            // 10/11=postincrement-or-control static/dynamic).
            let dr = (ext >> 13) & 1;
            let list_mode = (ext >> 11) & 0x3;
            let is_predec = list_mode & 0b10 == 0;
            let reg_list = if list_mode & 1 == 1 {
                // Dynamic list: the mask is in Dn, named by bits 6-4; the
                // rest of the low byte must be zero.
                if ext & 0x078F != 0 {
                    return Err("FMOVEM dynamic list with reserved bits set".into());
                }
                format!("d{}", (ext >> 4) & 0x7)
            } else {
                if ext & 0x0700 != 0 || ext & 0xFF == 0 {
                    return Err("FMOVEM static list empty or with reserved bits set".into());
                }
                let raw_mask = (ext & 0xFF) as u8;
                let mask = if is_predec {
                    raw_mask
                } else {
                    reverse_fp_mask(raw_mask)
                };
                fpu_reg_list_text(mask)
            };
            // Memory only: -(An) to store, (An)+ to load, nothing written
            // to PC-relative or immediate.
            // The list order belongs to the mode.
            let bad = ea_mode < 2
                || (ea_mode == 7 && ea_reg == 4)
                || is_predec != (ea_mode == 4)
                || (dr == 1 && (ea_mode == 3 || (ea_mode == 7 && ea_reg >= 2)))
                || (dr == 0 && ea_mode == 4);
            if bad {
                return Err("addressing mode not allowed for FMOVEM".into());
            }
            let ea = decode_ea(ea_mode, ea_reg, "x", stream, inst_pc, cpu)?;
            if dr == 1 {
                operands.push(DecodedOperand::special(reg_list));
                operands.push(DecodedOperand::from_ea(ea));
            } else {
                operands.push(DecodedOperand::from_ea(ea));
                operands.push(DecodedOperand::special(reg_list));
            }
            Ok(("fmovem".into(), operands, target_addr))
        }
        0b100 | 0b101 => {
            // FMOVE <-> FPU control register(s) (FPCR/FPSR/FPIAR). bit13 is dr
            // (1 = ctrl -> EA, 0 = EA -> ctrl); bits12-10 are the control-register mask.
            let dr = (ext >> 13) & 1;
            let mask = (ext >> 10) & 0x7;
            // At least one register; Dn and #imm hold one long, An only
            // FPIAR; nothing is stored to PC-relative or immediate.
            let single = mask.count_ones() == 1;
            let bad = mask == 0
                || ext & 0x03FF != 0
                || (ea_mode == 0 && !single)
                || (ea_mode == 1 && mask != 1)
                || (ea_mode == 7 && ea_reg == 4 && !single)
                || (dr == 1 && ea_mode == 7 && ea_reg >= 2);
            if bad {
                return Err("addressing mode not allowed for an FPU control register move".into());
            }
            let reg_list = fpu_ctrl_list_name(mask);
            let ea = decode_ea(ea_mode, ea_reg, "l", stream, inst_pc, cpu)?;
            if dr == 1 {
                operands.push(DecodedOperand::special(reg_list));
                operands.push(DecodedOperand::from_ea(ea));
            } else {
                operands.push(DecodedOperand::from_ea(ea));
                operands.push(DecodedOperand::special(reg_list));
            }
            Ok(("fmove".into(), operands, target_addr))
        }
        0b010 | 0b011 => {
            // <ea>,FPn (group 010) or FPn,<ea> (group 011): arithmetic, FMOVE,
            // FMOVECR (src format specifier 0b111), or FSINCOS (cmd bits 6-5 = 01).
            let rm_dst = ((ext >> 7) & 0x7) as u8;
            let cmd = ext & 0x7F;
            let fmt = (ext >> 10) & 0x7;
            // FMOVECR has no EA. Otherwise: no An, Dn only for the formats
            // that fit in it (.l .s .w .b), and a store needs an alterable
            // destination.
            let is_fmovecr = group == 0b010 && fmt == 0b111;
            let dn_fits = matches!(fmt, 0 | 1 | 4 | 6);
            let bad = !is_fmovecr
                && (ea_mode == 1
                    || (ea_mode == 0 && !dn_fits)
                    || (group == 0b011 && ea_mode == 7 && ea_reg >= 2));
            if bad {
                return Err("addressing mode not allowed for this FPU operation".into());
            }

            if group == 0b010 && fmt == 0b111 {
                // FMOVECR #rom_offset,FPn takes no EA; its field is zero.
                if op & 0x3F != 0 {
                    return Err("FMOVECR with an addressing mode".into());
                }
                let rom_offset = ext & 0x7F;
                operands.push(DecodedOperand::special(format!("#${:x}", rom_offset)));
                operands.push(DecodedOperand::special(format!("fp{}", rm_dst)));
                return Ok(("fmovecr".into(), operands, target_addr));
            }
            if group == 0b011 && (fmt == 0b011 || fmt == 0b111) {
                // FMOVE.P FPn,<ea>{k-factor}: the store direction of packed-decimal
                // FMOVE reuses bits 6-0 for a k-factor instead of an arithmetic
                // opclass/opmode (see `enc_fpu.rs::KFactor` for the encoding
                // derivation, verified against reference output) — fmt=3 (0b011) is
                // a static k-factor (bits 6-0 = full 7-bit two's complement value),
                // fmt=7 (0b111) is dynamic (bits 6-4 = Dn, bits 3-0 = 0). Without this
                // branch, `cmd` (bits 6-0) gets fed to `fpu_arith_name` below, which
                // only recognizes it as a valid opclass by coincidence for k=0 (cmd=0
                // happens to mean plain "fmove") and errors ("unknown FPU arithmetic
                // opclass/opmode") for every other k-factor value.
                let suffix = if fmt == 0b011 {
                    // Sign-extend from bit 6 (the k-factor is a 7-bit,
                    // not 8-bit, two's complement value) — `as i8` alone
                    // would leave e.g. 0x7b (-5) as +123.
                    let raw = cmd & 0x7F;
                    let k = if raw & 0x40 != 0 {
                        raw as i32 - 128
                    } else {
                        raw as i32
                    };
                    format!("{{#{}}}", k)
                } else {
                    if cmd & 0xF != 0 {
                        return Err("dynamic k-factor with reserved bits set".into());
                    }
                    format!("{{d{}}}", (cmd >> 4) & 0x7)
                };
                let ea = decode_ea(ea_mode, ea_reg, "p", stream, inst_pc, cpu)?;
                operands.push(DecodedOperand::special(format!("fp{}", rm_dst)));
                operands.push(DecodedOperand::from_ea_with_suffix(ea, suffix));
                return Ok(("fmove.p".into(), operands, target_addr));
            }
            if group == 0b010 && (cmd & 0x78) == 0x30 {
                // FSINCOS <ea>,FPc:FPd - cmd bits 6-3 = 0110, cos_dst in cmd bits 2-0,
                // sin_dst (the "destination register" field) in ext bits 9-7.
                let cos_dst = cmd & 0x7;
                let suffix = fpu_fmt_suffix(fmt);
                let ea = decode_ea(ea_mode, ea_reg, suffix, stream, inst_pc, cpu)?;
                operands.push(DecodedOperand::from_ea(ea));
                operands.push(DecodedOperand::special(format!(
                    "fp{}:fp{}",
                    cos_dst, rm_dst
                )));
                return Ok((format!("fsincos.{suffix}"), operands, target_addr));
            }

            // Opclass 011 is FMOVE FPn,<ea> and nothing else: bits 6-0
            // are a k-factor (zero for every format but packed), not an
            // opmode, so `f210 7022` is not an `fadd fp0,(a0)`.
            if group == 0b011 && cmd != 0 {
                return Err("FMOVE to memory with a non-zero opmode field".into());
            }
            let base_mnemonic = fpu_arith_name(cmd)
                .or_else(|| fpu_short_name(cmd, cpu))
                .ok_or("unknown FPU arithmetic opclass/opmode")?;
            let suffix = fpu_fmt_suffix(fmt);
            let ea = decode_ea(ea_mode, ea_reg, suffix, stream, inst_pc, cpu)?;
            // Only append the size suffix when it isn't the assembler's default (word,
            // verified against reference output for unsuffixed <ea>,FPn arithmetic/FMOVE),
            // so a plain round-trip doesn't spuriously widen to e.g. `fadd.w`.
            let mnemonic = if suffix == "w" {
                base_mnemonic.to_string()
            } else {
                format!("{}.{}", base_mnemonic, suffix)
            };
            if group == 0b010 {
                operands.push(DecodedOperand::from_ea(ea));
                // FTST has no destination; a 0 there is not one.
                if !(cmd == FTST && rm_dst == 0) {
                    operands.push(DecodedOperand::special(format!("fp{}", rm_dst)));
                }
            } else {
                operands.push(DecodedOperand::special(format!("fp{}", rm_dst)));
                operands.push(DecodedOperand::from_ea(ea));
            }
            Ok((mnemonic, operands, target_addr))
        }
        0b000 => {
            // FPn,FPm (reg-reg) or FPn (monadic, src==dst): R/M=0, source register in
            // bits 12-10, destination register in bits 9-7, opclass/opmode in bits 6-0.
            if op & 0x3F != 0 {
                return Err("FPU register operation with an addressing mode".into());
            }
            let src_reg = (ext >> 10) & 0x7;
            let dst_reg = (ext >> 7) & 0x7;
            let cmd = ext & 0x7F;

            if (cmd & 0x78) == 0x30 {
                // FSINCOS FPn,FPc:FPd (reg-reg form).
                let cos_dst = cmd & 0x7;
                operands.push(DecodedOperand::special(format!("fp{}", src_reg)));
                operands.push(DecodedOperand::special(format!(
                    "fp{}:fp{}",
                    cos_dst, dst_reg
                )));
                return Ok(("fsincos".into(), operands, target_addr));
            }

            let mnemonic = fpu_arith_name(cmd)
                .or_else(|| fpu_short_name(cmd, cpu))
                .ok_or("unknown FPU arithmetic opclass/opmode")?;
            operands.push(DecodedOperand::special(format!("fp{}", src_reg)));
            if !(cmd == FTST && dst_reg == 0) {
                operands.push(DecodedOperand::special(format!("fp{}", dst_reg)));
            }
            Ok((mnemonic.into(), operands, target_addr))
        }
        _ => Err("unknown FPU cpGEN extension-word group".into()),
    }
}

/// MOVEC control-register name for a 12-bit control-register field, the
/// reverse of the assembler's `cr_number` parser (`assembler.rs`).
/// Falls back to a raw hex form (accepted by the assembler as an immediate
/// operand, though not a real register mnemonic) for the reserved/unknown
/// range, so re-encoding a value this table doesn't recognize can still
/// round-trip instead of producing unparseable output.
/// MOVEC control register name; `Err` for a code no 68k defines, which
/// traps as an illegal instruction and has no assembler spelling.
/// A control register the CPU lacks makes MOVEC an illegal instruction.
fn check_movec_cpu(cr: u16, cpu: &str) -> Result<(), String> {
    match m68k_core::cpu_gate::movec_min_level(cr) {
        Some(min) if m68k_core::addressing::cpu_level(cpu) >= min => Ok(()),
        _ => Err(format!("MOVEC control register ${cr:03x} not on the {cpu}")),
    }
}

fn control_reg_name(cr: u16) -> Result<String, String> {
    Ok(match cr {
        0x000 => "sfc",
        0x001 => "dfc",
        0x002 => "cacr",
        0x003 => "tc",
        0x004 => "itt0",
        0x005 => "itt1",
        0x006 => "dtt0",
        0x007 => "dtt1",
        0x008 => "buscr",
        0x800 => "usp",
        0x801 => "vbr",
        0x802 => "caar",
        0x803 => "msp",
        0x804 => "isp",
        0x805 => "mmusr",
        0x806 => "urp",
        0x807 => "srp",
        0x808 => "pcr",
        _ => return Err(format!("unknown MOVEC control register ${cr:03x}")),
    }
    .to_string())
}

fn read_immediate(size: &str, stream: &mut InstructionStream) -> Result<EAOperand, String> {
    match size {
        "b" => {
            // The high byte of a byte immediate's word is zero in every
            // encoding an assembler emits; a word with it set is data.
            let word = stream.read_word()?;
            if word & 0xFF00 != 0 {
                return Err("byte immediate with a non-zero high byte".into());
            }
            Ok(EAOperand::Immediate(word as u64, "b".into()))
        }
        "w" => {
            let val = stream.read_word()? as u64;
            Ok(EAOperand::Immediate(val, "w".into()))
        }
        "l" => {
            let val = stream.read_long()? as u64;
            Ok(EAOperand::Immediate(val, "l".into()))
        }
        _ => Err(format!("unknown immediate size: {}", size)),
    }
}

fn format_movem_list(mask: u16) -> String {
    let mut regs = Vec::new();
    for i in 0..8 {
        if mask & (1 << i) != 0 {
            regs.push(format!("d{}", i));
        }
    }
    for i in 0..8 {
        if mask & (1 << (i + 8)) != 0 {
            regs.push(format!("a{}", i));
        }
    }
    if regs.is_empty() {
        return String::new();
    }

    fn group_regs(prefix: &str, regs: &[String]) -> Vec<String> {
        let mut nums: Vec<usize> = regs
            .iter()
            .filter(|r| r.starts_with(prefix))
            .map(|r| r[prefix.len()..].parse().unwrap())
            .collect();
        nums.sort();
        if nums.is_empty() {
            return vec![];
        }
        let mut groups = Vec::new();
        let mut start = nums[0];
        let mut prev = nums[0];
        for &n in &nums[1..] {
            if n == prev + 1 {
                prev = n;
            } else {
                if prev == start {
                    groups.push(format!("{}{}", prefix, start));
                } else {
                    groups.push(format!("{}{}-{}{}", prefix, start, prefix, prev));
                }
                start = n;
                prev = n;
            }
        }
        if prev == start {
            groups.push(format!("{}{}", prefix, start));
        } else {
            groups.push(format!("{}{}-{}{}", prefix, start, prefix, prev));
        }
        groups
    }

    let d_groups = group_regs("d", &regs);
    let a_groups = group_regs("a", &regs);
    [d_groups, a_groups].concat().join("/")
}

#[cfg(test)]
mod ea_validation_tests {
    use super::*;

    /// Decode a single instruction, returning just its mnemonic — or
    /// `"dc.w"` when the bytes did not resolve to an instruction at all.
    fn decode_one(bytes: &[u8]) -> String {
        decode_one_on(bytes, "68020")
    }

    #[test]
    fn invalid_encodings_are_data_and_missing_ones_decode() {
        let data = [
            (&[0x66, 0xFF, 0, 0, 0, 2][..], "68000"), // Bcc.L before the 68020
            (&[0xF2, 0xA0, 0x00, 0x02], "68040"),     // reserved FBcc condition
            (&[0xF2, 0x50, 0x4E, 0x71], "68040"),     // FScc word with bits 15-6 set
            (&[0xD0, 0x30, 0x01, 0x00], "68020"),     // full format, BD size 00
            (&[0xD0, 0x30, 0x01, 0x14], "68020"),     // full format, I/IS 100
            (&[0x4E, 0x7A, 0x08, 0x09], "68060"),     // unknown MOVEC register
            (&[0xD0, 0x08], "68000"),                 // add.b a0,d0
            (&[0xE0, 0xFA, 0x00, 0x02], "68000"),     // asr d16(pc)
            (&[0xE8, 0xD8, 0x08, 0x08], "68020"),     // bftst (a0)+
            (&[0xF3, 0x18], "68040"),                 // fsave (a0)+
            (&[0xF3, 0x60], "68040"),                 // frestore -(a0)
        ];
        for (bytes, cpu) in data {
            let m = decode_one_on(bytes, cpu);
            assert!(
                m == "dc.w" || m.starts_with("error"),
                "{bytes:02x?} {cpu}: {m}"
            );
        }
        for (bytes, cpu, want) in [
            (&[0xD0, 0x88][..], "68000", "add.l"),
            (&[0xB0, 0x88], "68000", "cmp.l"),
            (&[0xF2, 0xC1, 0, 0, 0, 0x0E], "68040", "fbeq.l"),
            (&[0x0E, 0xFC, 0x80, 0x80, 0x90, 0xC1], "68020", "cas2.l"),
            (&[0xF6, 0x08, 0, 0, 0x12, 0x34], "68040", "move16"),
            (&[0xF4, 0xD0], "68040", "cinvp"),
        ] {
            assert_eq!(decode_one_on(bytes, cpu), want, "{bytes:02x?}");
        }
    }

    fn decode_one_on(bytes: &[u8], cpu: &str) -> String {
        let mut stream = InstructionStream::new(bytes, 0x1000);
        match decode_next(&mut stream, cpu) {
            Ok((_, DecodeResult::Instruction(i))) => i.mnemonic,
            Ok((_, DecodeResult::DataWord(_))) => "dc.w".to_string(),
            Err(e) => format!("error: {}", e),
        }
    }

    /// Encodings the PRM rules out decode as data; their valid neighbours
    /// still decode. `(cpu, bytes, expected mnemonic or "dc.w")`.
    #[test]
    fn operand_rules_follow_the_prm() {
        let cases: &[(&str, &[u8], &str)] = &[
            // MOVEM registers to memory: no PC-relative destination.
            ("68000", &[0x48, 0xBA, 0x70, 0x10, 0x70, 0x20], "dc.w"),
            // TST: PC-relative/immediate and An only from the 68020 on.
            ("68000", &[0x4A, 0x3A, 0x00, 0x10], "dc.w"),
            ("68020", &[0x4A, 0x3A, 0x00, 0x10], "tst.b"),
            ("68020", &[0x4A, 0x48], "tst.w"),
            ("68020", &[0x4A, 0x08], "dc.w"),
            // BFINS writes: no PC-relative destination.
            ("68020", &[0xEF, 0xFA, 0x00, 0x10, 0x00, 0x20], "dc.w"),
            // Static BTST has no immediate destination.
            ("68000", &[0x08, 0x3C, 0x00, 0x10, 0x00, 0x20], "dc.w"),
            // PSAVE: control alterable or -(An); PRESTORE: control or (An)+.
            ("68030", &[0xF1, 0x18], "dc.w"),
            ("68030", &[0xF1, 0x10], "psave"),
            ("68030", &[0xF1, 0x58], "prestore"),
            // Reserved extension-word bits.
            ("68020", &[0x4C, 0x00, 0x70, 0x10], "dc.w"),
            ("68020", &[0x4C, 0x00, 0x18, 0x01], "muls.l"),
            ("68020", &[0x00, 0xD0, 0x08, 0x01], "dc.w"),
            ("68020", &[0xE8, 0xC0, 0x70, 0x10], "dc.w"),
            ("68000", &[0x00, 0x3C, 0x70, 0x10], "dc.w"),
            // FPU: no An operand, Dn only for .l/.s/.w/.b, a control
            // register move needs a register and Dn holds one of them.
            ("68040", &[0xF2, 0x08, 0x50, 0x22], "dc.w"),
            ("68040", &[0xF2, 0x00, 0x54, 0x00], "dc.w"),
            ("68040", &[0xF2, 0x00, 0x40, 0x00], "fmove.l"),
            ("68040", &[0xF2, 0x00, 0x98, 0x00], "dc.w"),
            ("68040", &[0xF2, 0x00, 0x80, 0x00], "dc.w"),
            ("68040", &[0xF2, 0x00, 0xE0, 0xFF], "dc.w"),
            // MOVEC control registers per CPU.
            ("68010", &[0x4E, 0x7A, 0x00, 0x03], "dc.w"),
            ("68040", &[0x4E, 0x7A, 0x00, 0x03], "movec"),
            ("68040", &[0x4E, 0x7A, 0x08, 0x08], "dc.w"),
            ("68060", &[0x4E, 0x7A, 0x08, 0x08], "movec"),
        ];
        for (cpu, bytes, expected) in cases {
            assert_eq!(decode_one_on(bytes, cpu), *expected, "{cpu} {bytes:02x?}");
        }
    }

    #[test]
    fn invalid_addressing_modes_decode_as_data() {
        // `000A 0050` is ORI.B with mode 001 (An) — byte access to an
        // address register, which is not an addressing mode at all. The
        // patterns carried the right category all along, but nothing
        // consulted it, so this rendered as `ori.b #$50,a2`: an
        // instruction that does not exist, produced from a data region.
        assert_eq!(decode_one(&[0x00, 0x0A, 0x00, 0x50]), "dc.w");
        assert_eq!(decode_one(&[0x00, 0x08, 0x00, 0x01]), "dc.w");
    }

    #[test]
    fn byte_access_to_an_address_register_is_data() {
        // MOVE.B -(A0),A1, SUBQ.B #7,A0, MOVE.B A0,-(SP): none exists,
        // all came out of data regions.
        assert_eq!(decode_one(&[0x12, 0x60]), "dc.w");
        assert_eq!(decode_one(&[0x5F, 0x08]), "dc.w");
        assert_eq!(decode_one(&[0x1F, 0x48, 0xE7, 0xC0]), "dc.w");
        // The word and long forms on An are real instructions.
        assert_eq!(decode_one(&[0x5F, 0x48]), "subq.w");
        assert_eq!(decode_one(&[0x30, 0x48]), "movea.w");
        assert_eq!(decode_one(&[0x20, 0x48]), "movea.l");
        assert_eq!(decode_one(&[0x30, 0x40]), "movea.w");
    }

    #[test]
    fn non_canonical_encodings_are_data() {
        // ORI.B #$ff,D0 with the immediate's high byte set (0000 FFFF is
        // the Kickstart ROM header); an index word with scale bits on a
        // 68000 (the brief format's bits 10-8 are reserved there).
        assert_eq!(decode_one(&[0x00, 0x00, 0xFF, 0xFF]), "dc.w");
        assert_eq!(decode_one(&[0x00, 0x00, 0x00, 0xFF]), "ori.b");
        assert_eq!(decode_one(&[0x08, 0x04, 0x08, 0xA4]), "dc.w"); // btst #$08a4,d4
        assert_eq!(decode_one(&[0x08, 0x04, 0x00, 0x04]), "btst");
        assert_eq!(decode_one_on(&[0x20, 0x70, 0x5E, 0x08], "68000"), "dc.w");
        assert_eq!(decode_one_on(&[0x20, 0x70, 0x5E, 0x08], "68020"), "movea.l");
        assert_eq!(decode_one_on(&[0x20, 0x70, 0x58, 0x08], "68000"), "movea.l");
    }

    #[test]
    fn movem_without_registers_or_with_the_wrong_step_is_data() {
        assert_eq!(decode_one(&[0x48, 0x9C, 0x00, 0x00]), "dc.w"); // movem.w ,(a4)+
        assert_eq!(decode_one(&[0x48, 0x9C, 0x00, 0x03]), "dc.w"); // movem.w d0-d1,(a4)+
        assert_eq!(decode_one(&[0x4C, 0xA4, 0x00, 0x03]), "dc.w"); // movem.w -(a4),d0-d1
        assert_eq!(decode_one(&[0x48, 0xA4, 0x00, 0x03]), "movem.w"); // movem.w d0-d1,-(a4)... mask reversed, still a list
        assert_eq!(decode_one(&[0x4C, 0x9C, 0x00, 0x03]), "movem.w"); // movem.w (a4)+,d0-d1
    }

    #[test]
    fn branches_to_odd_addresses_are_data() {
        // BRA.S with displacement $51 lands on an odd address; so does
        // DBF with a word displacement of 1. Both came out of a data
        // region and are address errors, not instructions.
        assert_eq!(decode_one(&[0x60, 0x51]), "dc.w");
        assert_eq!(decode_one(&[0x51, 0xC8, 0x00, 0x01]), "dc.w");
        assert_eq!(decode_one(&[0x60, 0x50]), "bra.s");
    }

    #[test]
    fn move_to_a_non_alterable_destination_is_data() {
        // MOVE.B D2,#imm and MOVE.L -(A0),(d16,PC): mode 7 registers 4
        // and 2 as destination.
        assert_eq!(decode_one(&[0x19, 0xC2, 0x00, 0x00]), "dc.w");
        // ADDQ.W #5,(d16,PC): a quick operand must be alterable.
        assert_eq!(decode_one(&[0x5A, 0x7A, 0xF7, 0xD7]), "dc.w");
        assert_eq!(decode_one(&[0x5A, 0x78, 0x00, 0x10]), "addq.w");
        assert_eq!(decode_one(&[0x27, 0xE0, 0x00, 0x10]), "dc.w");
        assert_eq!(decode_one(&[0x23, 0xE0, 0x00, 0x00, 0x10, 0x00]), "move.l");
    }

    #[test]
    fn valid_data_register_forms_still_decode() {
        // The category test must not be stricter than the hardware. Several
        // patterns said ALTERABLE_MEMORY where the instruction also accepts
        // Dn — NBCD, CLR, Scc, TAS, NEG, NOT and MOVE from SR among them.
        for (bytes, want) in [
            (vec![0x48, 0x00], "nbcd"),   // NBCD D0
            (vec![0x42, 0x40], "clr.w"),  // CLR.W D0
            (vec![0x54, 0xC0], "scc"),    // SCC D0
            (vec![0x4A, 0xC0], "tas"),    // TAS D0
            (vec![0x44, 0x40], "neg.w"),  // NEG.W D0
            (vec![0x46, 0x40], "not.w"),  // NOT.W D0
            (vec![0x40, 0xC0], "move.w"), // MOVE SR,D0
            (vec![0x42, 0xC0], "move.w"), // MOVE CCR,D0
        ] {
            let got = decode_one(&bytes);
            assert!(
                got.starts_with(want),
                "{:02x?} decoded as {:?}, expected {}",
                bytes,
                got,
                want
            );
        }
    }

    #[test]
    fn address_register_sources_still_decode() {
        // ADDA/SUBA/CMPA take *any* addressing mode, An included; their
        // patterns said DATA, which excludes it, so `adda.l a0,a1` (d3c8)
        // would have become a data word.
        for bytes in [
            vec![0xD3, 0xC8], // ADDA.L A0,A1
            vec![0x93, 0xC8], // SUBA.L A0,A1
            vec![0xB3, 0xC8], // CMPA.L A0,A1
        ] {
            assert_ne!(decode_one(&bytes), "dc.w", "{:02x?} lost", bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_nop() {
        let bytes = [0x4E, 0x71];
        let mut stream = InstructionStream::new(&bytes, 0);
        let (_addr, result) = decode_next(&mut stream, "68000").unwrap();
        if let DecodeResult::Instruction(inst) = result {
            assert_eq!(inst.mnemonic, "nop");
            assert!(inst.operands.is_empty());
        } else {
            panic!("Expected instruction");
        }
    }

    #[test]
    fn test_decode_rts() {
        let bytes = [0x4E, 0x75];
        let mut stream = InstructionStream::new(&bytes, 0);
        let (_addr, result) = decode_next(&mut stream, "68000").unwrap();
        if let DecodeResult::Instruction(inst) = result {
            assert_eq!(inst.mnemonic, "rts");
        } else {
            panic!("Expected instruction");
        }
    }

    #[test]
    fn test_decode_moveq() {
        let bytes = [0x70, 0x05];
        let mut stream = InstructionStream::new(&bytes, 0);
        let (_addr, result) = decode_next(&mut stream, "68000").unwrap();
        if let DecodeResult::Instruction(inst) = result {
            assert_eq!(inst.mnemonic, "moveq");
        } else {
            panic!("Expected instruction");
        }
    }

    /// Regression: the brief-format index extension word's scale bits
    /// (9-8, 68020+) were previously dropped during decode and hardcoded
    /// to 1 in formatting, so a scaled index like `D1.W*4` silently
    /// disassembled as `D1.W` even though the assembler encodes the scale
    /// correctly — a round-trip break for every scaled brief-format index.
    #[test]
    fn test_decode_brief_index_scale_is_preserved() {
        let labels = std::collections::HashMap::new();
        // LEA $4(A0,D1.W*4),A2 -> 45F0 1404 (assembled/verified via CLI).
        let bytes = [0x45, 0xF0, 0x14, 0x04];
        let mut stream = InstructionStream::new(&bytes, 0);
        let (_addr, result) = decode_next(&mut stream, "68020").unwrap();
        if let DecodeResult::Instruction(inst) = result {
            assert_eq!(inst.mnemonic, "lea");
            assert_eq!(inst.operands[0].format(&labels), "$4(a0,d1.w*4)");
        } else {
            panic!("Expected instruction");
        }
    }

    #[test]
    fn test_decode_rtd() {
        let bytes = [0x4E, 0x74, 0x00, 0x0C];
        let mut stream = InstructionStream::new(&bytes, 0);
        let (_addr, result) = decode_next(&mut stream, "68010").unwrap();
        if let DecodeResult::Instruction(inst) = result {
            assert_eq!(inst.mnemonic, "rtd");
            assert_eq!(inst.operands.len(), 1);
        } else {
            panic!("Expected RTD instruction, got data word");
        }
    }

    // FPU decoder tests. Reference bytes verified against reference output
    // (see crates/m68k-asm/src/enc_fpu.rs for the matching encoder-side verification).
    fn decode_one(bytes: &[u8], cpu: &str) -> DecodedInstruction {
        let mut stream = InstructionStream::new(bytes, 0x1000);
        match decode_next(&mut stream, cpu).unwrap().1 {
            DecodeResult::Instruction(inst) => inst,
            DecodeResult::DataWord(_) => panic!("expected instruction, got data word"),
        }
    }

    #[test]
    fn test_decode_fadd_dn_default_word() {
        // Reference encoding: fadd d0,fp2 -> f2005122 (no suffix -> word specifier, not extended)
        let inst = decode_one(&[0xF2, 0x00, 0x51, 0x22], "68040");
        assert_eq!(inst.mnemonic, "fadd");
    }

    #[test]
    fn opclass_011_with_an_opmode_is_not_an_instruction() {
        // f210 7022 would be "fadd fp0,(a0)", which does not exist: opclass
        // 011 is FMOVE to memory, with a k-factor rather than an opmode in
        // bits 6-0. It falls back to a data word.
        let mut stream = InstructionStream::new(&[0xF2, 0x10, 0x70, 0x22], 0x1000);
        assert!(matches!(
            decode_next(&mut stream, "68040").unwrap().1,
            DecodeResult::DataWord(_)
        ));
        // f210 7000 is a real fmove.w fp0,(a0).
        let inst = decode_one(&[0xF2, 0x10, 0x70, 0x00], "68040");
        assert_eq!(inst.mnemonic, "fmove");
    }

    #[test]
    fn test_decode_fadd_dn_long_suffix_shown() {
        // Reference encoding: fadd.l d0,fp2 -> f2004122
        let inst = decode_one(&[0xF2, 0x00, 0x41, 0x22], "68040");
        assert_eq!(inst.mnemonic, "fadd.l");
    }

    #[test]
    fn test_decode_fadd_reg_reg() {
        // Reference encoding: fadd fp1,fp2 -> f2000522
        let inst = decode_one(&[0xF2, 0x00, 0x05, 0x22], "68040");
        assert_eq!(inst.mnemonic, "fadd");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "fp1");
        assert_eq!(inst.operands[1].format(&labels), "fp2");
    }

    #[test]
    fn test_decode_fmove_ctrl_reg_direction() {
        // Reference encoding: fmove fpiar,d0 -> f200a400 (ctrl -> EA) vs fmove d0,fpiar -> f2008400 (EA -> ctrl)
        let labels = HashMap::new();
        let to_dn = decode_one(&[0xF2, 0x00, 0xA4, 0x00], "68040");
        assert_eq!(to_dn.operands[0].format(&labels), "fpiar");
        assert_eq!(to_dn.operands[1].format(&labels), "d0");

        let from_dn = decode_one(&[0xF2, 0x00, 0x84, 0x00], "68040");
        assert_eq!(from_dn.operands[0].format(&labels), "d0");
        assert_eq!(from_dn.operands[1].format(&labels), "fpiar");
    }

    #[test]
    fn test_decode_fmovem_predec_mask_not_reversed() {
        // Reference encoding: fmovem fp0/fp1,-(a7) -> f227e003
        let inst = decode_one(&[0xF2, 0x27, 0xE0, 0x03], "68040");
        assert_eq!(inst.mnemonic, "fmovem");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "fp0-fp1");
    }

    #[test]
    fn test_decode_fmovem_nonpredec_mask_reversed() {
        // Reference encoding: fmovem fp0/fp1,(a0) -> f210f0c0 (postincrement/control: mask stored reversed)
        let inst = decode_one(&[0xF2, 0x10, 0xF0, 0xC0], "68040");
        assert_eq!(inst.mnemonic, "fmovem");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "fp0-fp1");
    }

    #[test]
    fn test_decode_fmovem_mem_to_regs_mask_reversed() {
        // Reference encoding: fmovem (a0)+,fp0/fp1 -> f218d0c0
        let inst = decode_one(&[0xF2, 0x18, 0xD0, 0xC0], "68040");
        assert_eq!(inst.mnemonic, "fmovem");
        let labels = HashMap::new();
        assert_eq!(inst.operands[1].format(&labels), "fp0-fp1");
    }

    #[test]
    fn test_decode_fmovecr() {
        // Reference encoding: fmovecr #0,fp0 -> f2005c00
        let inst = decode_one(&[0xF2, 0x00, 0x5C, 0x00], "68040");
        assert_eq!(inst.mnemonic, "fmovecr");
    }

    #[test]
    fn test_decode_fsincos_reg_reg() {
        // Reference encoding: fsincos fp1,fp2:fp3 -> f20005b2
        let inst = decode_one(&[0xF2, 0x00, 0x05, 0xB2], "68040");
        assert_eq!(inst.mnemonic, "fsincos");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "fp1");
        assert_eq!(inst.operands[1].format(&labels), "fp2:fp3");
    }

    #[test]
    fn test_decode_ftst_and_the_68040_short_forms() {
        // Reference encodings: ftst.x fp3 -> f2000c3a, ftst.s d5 -> f205443a,
        // fsabs.x fp0,fp1 -> f20000d8, fdneg.d (a0),fp1 -> f21054de.
        let labels = HashMap::new();
        let text = |bytes: &[u8]| {
            let inst = decode_one(bytes, "68040");
            let ops: Vec<String> = inst.operands.iter().map(|o| o.format(&labels)).collect();
            format!("{} {}", inst.mnemonic, ops.join(","))
        };
        assert_eq!(text(&[0xF2, 0x00, 0x0C, 0x3A]), "ftst fp3");
        assert_eq!(text(&[0xF2, 0x05, 0x44, 0x3A]), "ftst.s d5");
        assert_eq!(text(&[0xF2, 0x00, 0x00, 0xD8]), "fsabs fp0,fp1");
        assert_eq!(text(&[0xF2, 0x10, 0x54, 0xDE]), "fdneg.d (a0),fp1");
    }

    #[test]
    fn test_decode_fbeq_word() {
        // Reference encoding: fbeq $1010 (at pc=$1000) -> f281000e
        let inst = decode_one(&[0xF2, 0x81, 0x00, 0x0E], "68040");
        assert_eq!(inst.mnemonic, "fbeq");
        assert_eq!(inst.target_address, Some(0x1010));
    }

    #[test]
    fn test_decode_fbeq_long() {
        // Reference encoding: fbeq.l $1010 (at pc=$1000) -> f2c10000000e
        let inst = decode_one(&[0xF2, 0xC1, 0x00, 0x00, 0x00, 0x0E], "68040");
        assert_eq!(inst.mnemonic, "fbeq.l");
        assert_eq!(inst.target_address, Some(0x1010));
    }

    /// Reference bytes for FMOVE.P k-factor decoding, verified against
    /// reference output. Previously `FMOVE.P FPn,<ea>{...}`
    /// with any nonzero k-factor decoded as "unknown FPU arithmetic
    /// opclass/opmode" — bits 6-0 hold a k-factor rather than an
    /// arithmetic opclass for this store-direction packed-decimal form,
    /// which the generic `fpu_arith_name` lookup didn't know about.
    #[test]
    fn test_decode_fmove_p_static_kfactor_matches_reference() {
        // Reference encoding: fmove.p fp0,(a0){#5} -> f2106c05
        let inst = decode_one(&[0xF2, 0x10, 0x6C, 0x05], "68020");
        assert_eq!(inst.mnemonic, "fmove.p");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "fp0");
        assert_eq!(inst.operands[1].format(&labels), "(a0){#5}");
    }

    #[test]
    fn test_decode_fmove_p_static_negative_kfactor_matches_reference() {
        // Reference encoding: fmove.p fp0,(a0){#-5} -> f2106c7b
        let inst = decode_one(&[0xF2, 0x10, 0x6C, 0x7B], "68020");
        let labels = HashMap::new();
        assert_eq!(inst.operands[1].format(&labels), "(a0){#-5}");
    }

    #[test]
    fn test_decode_fmove_p_static_kfactor_extremes_match_reference() {
        // Reference encoding: {#63} -> f2106c3f ; {#-64} -> f2106c40
        let labels = HashMap::new();
        let inst = decode_one(&[0xF2, 0x10, 0x6C, 0x3F], "68020");
        assert_eq!(inst.operands[1].format(&labels), "(a0){#63}");
        let inst = decode_one(&[0xF2, 0x10, 0x6C, 0x40], "68020");
        assert_eq!(inst.operands[1].format(&labels), "(a0){#-64}");
    }

    #[test]
    fn test_decode_fmove_p_dynamic_kfactor_matches_reference() {
        // Reference encoding: fmove.p fp0,(a0){d3} -> f2107c30
        let inst = decode_one(&[0xF2, 0x10, 0x7C, 0x30], "68020");
        assert_eq!(inst.mnemonic, "fmove.p");
        let labels = HashMap::new();
        assert_eq!(inst.operands[1].format(&labels), "(a0){d3}");
    }

    #[test]
    fn test_decode_fmove_p_no_kfactor_defaults_to_zero() {
        // fmove.p fp0,(a0) with no {...} at all -> f2106c00, same bit
        // pattern as an explicit {#0}.
        let inst = decode_one(&[0xF2, 0x10, 0x6C, 0x00], "68020");
        let labels = HashMap::new();
        assert_eq!(inst.operands[1].format(&labels), "(a0){#0}");
    }

    /// Fuzzing regression (cargo-fuzz `disassemble` target): FBcc's target
    /// address computation was `(ext_pc as i32 + d32) as u32`, a plain
    /// (non-wrapping) i32 addition that panics ("attempt to add with
    /// overflow") for the same reason real m68k addresses wrap at the
    /// 32-bit boundary — a large displacement decoded near the top of the
    /// address space overflows i32 addition. The same pattern (Bcc, DBcc,
    /// and every FPU branch/loop variant) was fixed with `wrapping_add`
    /// throughout this file; this covers the FpuBcc long-displacement form
    /// specifically, at an origin close to `i32::MAX`.
    #[test]
    fn test_decode_fbcc_long_near_i32_max_does_not_panic() {
        let bytes = [0xF2, 0xC1, 0x7F, 0xFF, 0xFF, 0xFF];
        let mut stream = InstructionStream::new(&bytes, 0x7FFF_FFF0);
        let (_addr, result) = decode_next(&mut stream, "68040").unwrap();
        assert!(matches!(result, DecodeResult::Instruction(_)));
    }

    #[test]
    fn test_decode_fdbeq() {
        // Reference encoding: fdbeq d0,$1010 (at pc=$1000) -> f2480001000c
        let inst = decode_one(&[0xF2, 0x48, 0x00, 0x01, 0x00, 0x0C], "68040");
        assert_eq!(inst.mnemonic, "fdbeq");
        assert_eq!(inst.target_address, Some(0x1010));
    }

    #[test]
    fn test_decode_fseq() {
        // Reference encoding: fseq d0 -> f2400001
        let inst = decode_one(&[0xF2, 0x40, 0x00, 0x01], "68040");
        assert_eq!(inst.mnemonic, "fseq");
    }

    #[test]
    fn test_decode_ftrapeq_no_operand() {
        // Reference encoding: ftrapeq -> f27c0001
        let inst = decode_one(&[0xF2, 0x7C, 0x00, 0x01], "68040");
        assert_eq!(inst.mnemonic, "ftrapeq");
        assert!(inst.operands.is_empty());
    }

    #[test]
    fn test_decode_ftrapeq_word() {
        // Reference encoding: ftrapeq.w #1234 -> f27a000104d2
        let inst = decode_one(&[0xF2, 0x7A, 0x00, 0x01, 0x04, 0xD2], "68040");
        assert_eq!(inst.mnemonic, "ftrapeq.w");
    }

    #[test]
    fn test_decode_ftrapeq_long() {
        // Reference encoding: ftrapeq.l #12345678 -> f27b000100bc614e
        let inst = decode_one(&[0xF2, 0x7B, 0x00, 0x01, 0x00, 0xBC, 0x61, 0x4E], "68040");
        assert_eq!(inst.mnemonic, "ftrapeq.l");
    }

    #[test]
    fn test_decode_fnop() {
        // Reference encoding: fnop -> f2800000 (fbf to the next word)
        let inst = decode_one(&[0xF2, 0x80, 0x00, 0x00], "68040");
        assert_eq!(inst.mnemonic, "fnop");
    }

    #[test]
    fn test_decode_fsave() {
        // Reference encoding: fsave -(a0) -> f320
        let inst = decode_one(&[0xF3, 0x20], "68040");
        assert_eq!(inst.mnemonic, "fsave");
    }

    #[test]
    fn test_decode_frestore() {
        // Reference encoding: frestore (a0)+ -> f358
        let inst = decode_one(&[0xF3, 0x58], "68040");
        assert_eq!(inst.mnemonic, "frestore");
    }

    #[test]
    fn test_decode_fpu_requires_68020_or_later() {
        let bytes = [0xF2, 0x00, 0x05, 0x22];
        let mut stream = InstructionStream::new(&bytes, 0x1000);
        // On 68000, the F-line opcode has no matching pattern and falls back to a data word.
        let (_addr, result) = decode_next(&mut stream, "68000").unwrap();
        assert!(matches!(result, DecodeResult::DataWord(_)));
    }

    // MOVEP/BKPT decoder tests. Reference bytes verified against reference encodings
    // output. Regression tests for a pattern-ordering/masking bug: MOVEP's original
    // mask only matched the mem->reg/.w opmode and was itself shadowed by BTST's
    // wider mask; BKPT was shadowed by PEA.

    #[test]
    fn test_decode_movep_all_opmodes() {
        // Reference encoding: movep.w 4(a0),d0 / movep.l 4(a0),d0 / movep.w d0,4(a0) / movep.l d0,4(a0)
        // -> 0108 0004 / 0148 0004 / 0188 0004 / 01c8 0004
        let cases: [(u16, &str); 4] = [
            (0x0108, "movep.w"),
            (0x0148, "movep.l"),
            (0x0188, "movep.w"),
            (0x01C8, "movep.l"),
        ];
        for (op, expected_mnemonic) in cases {
            let bytes = [(op >> 8) as u8, op as u8, 0x00, 0x04];
            let inst = decode_one(&bytes, "68020");
            assert_eq!(inst.mnemonic, expected_mnemonic);
        }
    }

    #[test]
    fn test_decode_movep_direction() {
        // Reference encoding: movep.w 4(a0),d0 -> mem-to-reg (Dn is the destination, i.e. second operand)
        let inst = decode_one(&[0x01, 0x08, 0x00, 0x04], "68020");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "$4(a0)");
        assert_eq!(inst.operands[1].format(&labels), "d0");

        // Reference encoding: movep.w d0,4(a0) -> reg-to-mem (Dn is the source, i.e. first operand)
        let inst = decode_one(&[0x01, 0x88, 0x00, 0x04], "68020");
        assert_eq!(inst.operands[0].format(&labels), "d0");
        assert_eq!(inst.operands[1].format(&labels), "$4(a0)");
    }

    #[test]
    fn test_decode_movep_does_not_shadow_btst_bchg_bclr_bset() {
        // Reference encoding: btst d0,d1 / bchg d0,d1 / bclr d0,d1 / bset d0,d1 -> 0101/0141/0181/01c1
        let cases: [(u16, &str); 4] = [
            (0x0101, "btst"),
            (0x0141, "bchg"),
            (0x0181, "bclr"),
            (0x01C1, "bset"),
        ];
        for (op, expected_mnemonic) in cases {
            let inst = decode_one(&[(op >> 8) as u8, op as u8], "68020");
            assert_eq!(inst.mnemonic, expected_mnemonic);
        }
    }

    #[test]
    fn test_decode_bkpt() {
        // Reference encoding: bkpt #5 -> 484d
        let inst = decode_one(&[0x48, 0x4D], "68020");
        assert_eq!(inst.mnemonic, "bkpt");
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "#$0005");
    }

    #[test]
    fn test_decode_bkpt_does_not_shadow_pea() {
        // Reference encoding: pea (a0) -> 4850
        let inst = decode_one(&[0x48, 0x50], "68020");
        assert_eq!(inst.mnemonic, "pea");
    }

    #[test]
    fn test_decode_link_l() {
        // Reference encoding: LINK.L A5,#$12345678 -> 480D 1234 5678
        let inst = decode_one(&[0x48, 0x0D, 0x12, 0x34, 0x56, 0x78], "68020");
        assert_eq!(inst.mnemonic, "link.l");
    }

    #[test]
    fn test_decode_link_l_does_not_shadow_nbcd() {
        // Reference encoding: nbcd (a0) -> 4810
        let inst = decode_one(&[0x48, 0x10], "68020");
        assert_eq!(inst.mnemonic, "nbcd");
    }

    #[test]
    fn test_decode_memory_indirect_preindexed_vs_postindexed() {
        // Reference encoding: move.l ([$10,a0,d1.w*2],$20),d2 -> 2430 1322 0010 0020 (preindexed)
        //       move.l ([$10,a0],d1.w*2,$20),d2 -> 2430 1326 0010 0020 (postindexed)
        // Regression test for a bug where the two forms were swapped.
        let labels = HashMap::new();

        let pre = decode_one(&[0x24, 0x30, 0x13, 0x22, 0x00, 0x10, 0x00, 0x20], "68020");
        assert_eq!(pre.operands[0].format(&labels), "([$10,a0,d1.w*2],$20)");

        let post = decode_one(&[0x24, 0x30, 0x13, 0x26, 0x00, 0x10, 0x00, 0x20], "68020");
        assert_eq!(post.operands[0].format(&labels), "([$10,a0],d1.w*2,$20)");
    }

    #[test]
    fn test_decode_memory_indirect_pc_relative_target_address() {
        // Reference encoding: move.l ([$1010,pc],d1.w*2),d2 (at pc=$1000) -> 243b 1325 000e
        // Regression test for the PC-relative target being off by 2 (the base
        // displacement length was subtracted but not the extension word's own
        // 2 bytes, landing on the position after the ext word instead of at it).
        let mut stream = InstructionStream::new(&[0x24, 0x3B, 0x13, 0x25, 0x00, 0x0E], 0x1000);
        let (_addr, result) = decode_next(&mut stream, "68020").unwrap();
        let inst = match result {
            DecodeResult::Instruction(inst) => inst,
            DecodeResult::DataWord(_) => panic!("expected instruction, got data word"),
        };
        let labels = HashMap::new();
        assert_eq!(inst.operands[0].format(&labels), "([$00001010,pc],d1.w*2)");
    }

    #[test]
    fn test_decode_exg_all_three_forms() {
        // Reference encoding: exg d0,d1 -> 0xC141, exg a0,a1 -> 0xC149, exg d2,a3 -> 0xC58B.
        // Regression test for the EXG patterns' mask being too narrow (0xF1C0,
        // missing bit 3 of the 5-bit opmode field), which let the three EXG
        // forms collide with each other and let AND's wider mask swallow them.
        let dd = decode_one(&[0xC1, 0x41], "68000");
        assert_eq!(dd.mnemonic, "exg");

        let aa = decode_one(&[0xC1, 0x49], "68000");
        assert_eq!(aa.mnemonic, "exg");

        let da = decode_one(&[0xC5, 0x8B], "68000");
        assert_eq!(da.mnemonic, "exg");
    }

    #[test]
    fn test_decode_exg_does_not_shadow_and() {
        // Reference encoding: and.l d0,d1 -> c280, and.l d0,(a1) -> c191
        let and1 = decode_one(&[0xC2, 0x80], "68000");
        assert_eq!(and1.mnemonic, "and.l");

        let and2 = decode_one(&[0xC1, 0x91], "68000");
        assert_eq!(and2.mnemonic, "and.l");
    }

    #[test]
    fn test_golden_decoder() {
        let data = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/golden/vectors.json"
        ))
        .expect("Failed to read golden vectors");
        let golden: serde_json::Value = serde_json::from_str(&data).expect("Failed to parse");
        let tests = golden["decoder_tests"]
            .as_array()
            .expect("decoder_tests not found");

        for t in tests {
            let name = t["name"].as_str().unwrap();
            let input_hex = t["input_hex"].as_str().unwrap();
            let expected = t["expected"].as_str().unwrap();
            let cpu = t["cpu"].as_str().unwrap();

            let bytes =
                hex::decode(input_hex).unwrap_or_else(|_| panic!("Invalid hex in {}", name));
            let mut stream = InstructionStream::new(&bytes, 0);
            let (_addr, result) = decode_next(&mut stream, cpu)
                .unwrap_or_else(|_| panic!("Failed to decode {}", name));

            let labels = HashMap::new();
            let formatted = match result {
                DecodeResult::Instruction(inst) => inst.format(&labels),
                DecodeResult::DataWord(dw) => dw.format(&labels),
            };

            let expected_n = expected.replace(" ", "");
            let actual_n = formatted.replace(" ", "");
            assert_eq!(
                actual_n, expected_n,
                "Golden test '{}' failed: expected '{}', got '{}'",
                name, expected, formatted
            );
        }
    }
}
