//! MMU, cache, and misc 68030/68040/68060 privileged-instruction encoders.

use m68k_core::ea_categories::ea::*;
use m68k_core::errors::AsmError;
use m68k_core::operands::Operand;

use crate::ea_encode::encode_ea;

fn cpu_level(cpu: &str) -> u8 {
    match cpu {
        "68000" => 0,
        "68010" => 1,
        "68020" => 2,
        "68030" => 3,
        "68040" => 4,
        "68060" => 5,
        _ => 5,
    }
}

fn check_cpu(cpu: &str, min: &str) -> Result<(), AsmError> {
    if cpu_level(cpu) < cpu_level(min) {
        Err(AsmError::new(format!("requires {} or later", min)))
    } else {
        Ok(())
    }
}

/// The 5-bit FC field of an immediate function code `#fc`: `10XXX`, or
/// `1DDDD` on the 68851, whose function codes have a DMA bit.
/// The other encodings are `00000` SFC, `00001` DFC and `01RRR` Dn.
pub fn fc_immediate(fc: i64, cpu: &str) -> Result<u16, AsmError> {
    let max = fc_max(cpu);
    if (0..=max).contains(&fc) {
        Ok(0b10_000 | fc as u16)
    } else {
        Err(AsmError::new(format!("function code {fc} is not 0..{max}")))
    }
}

/// Largest function code or function code mask.
fn fc_max(cpu: &str) -> i64 {
    if cpu_level(cpu) == cpu_level("68020") {
        15
    } else {
        7
    }
}

fn fc_mask(mask: i64, cpu: &str) -> Result<u16, AsmError> {
    let max = fc_max(cpu);
    if (0..=max).contains(&mask) {
        Ok(mask as u16)
    } else {
        Err(AsmError::new(format!("PFLUSH mask {mask} is not 0..{max}")))
    }
}

/// A 3-bit MMU field (search level), range-checked instead of
/// masked: `#8` used to become 0.
fn field3(v: i64, what: &str) -> Result<u16, AsmError> {
    match v {
        0..=7 => Ok(v as u16),
        _ => Err(AsmError::new(format!("{what} {v} is not 0..7"))),
    }
}

/// An MMU register PMOVE can name: its extension word bits and operand size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmuReg {
    ext: u16,
    size: MmuRegSize,
    /// First CPU with it; the 68851 counts as part of the 68020.
    min_cpu: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MmuRegSize {
    Byte,
    Word,
    Long,
    /// The root pointers: no register and no immediate operand holds one.
    Quad,
}

/// The PMOVE register called `name`, as the M68000 PRM (section 6) encodes
/// them: a 3-bit group and the P-Register field in bits 15-10, and the
/// breakpoint register number in bits 4-2.
pub fn mmu_reg(name: &str) -> Option<MmuReg> {
    use MmuRegSize::*;
    let upper = name.trim().to_uppercase();
    let numbered = |prefix: &str| match upper.strip_prefix(prefix)?.as_bytes() {
        [n @ b'0'..=b'7'] => Some(u16::from(n - b'0') << 2),
        _ => None,
    };
    let (code, num, size) = if let Some(num) = numbered("BAD") {
        (0b011_100, num, Word)
    } else if let Some(num) = numbered("BAC") {
        (0b011_101, num, Word)
    } else {
        let (code, size) = match upper.as_str() {
            "TC" => (0b010_000, Long),
            "DRP" => (0b010_001, Quad),
            "SRP" => (0b010_010, Quad),
            "CRP" => (0b010_011, Quad),
            "CAL" => (0b010_100, Byte),
            "VAL" => (0b010_101, Byte),
            "SCC" => (0b010_110, Byte),
            "AC" => (0b010_111, Word),
            // The 68851's name and the 68030's.
            "PSR" | "MMUSR" => (0b011_000, Word),
            "PCSR" => (0b011_001, Word),
            "TT0" => (0b000_010, Long),
            "TT1" => (0b000_011, Long),
            _ => return None,
        };
        (code, 0, size)
    };
    Some(MmuReg {
        ext: (code << 10) | num,
        size,
        min_cpu: if code >> 3 == 0 { "68030" } else { "68020" },
    })
}

/// Encode `PMOVE <ea>,MMUreg` or `PMOVE MMUreg,<ea>`, and `PMOVEFD`
/// (68030: load a register without flushing the ATC).
///
/// Extension word: the register's bits (see [`mmu_reg`]), bit 9 = R/W
/// (0 = to the MMU register), bit 8 = FD.
pub fn enc_pmove(
    ea_op: &Operand,
    mmu: MmuReg,
    to_mmu: bool,
    fd: bool,
    ext_pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, mmu.min_cpu)?;
    if fd {
        check_cpu(cpu, "68030")?;
        let loadable = matches!(mmu.size, MmuRegSize::Long | MmuRegSize::Quad);
        if !to_mmu || !loadable {
            return Err(AsmError::new(
                "PMOVEFD only loads TC, SRP, CRP, TT0 or TT1 (<ea>,MMUreg)",
            ));
        }
    }
    const PCSR: u16 = 0b011_001 << 10;
    if to_mmu && mmu.ext == PCSR {
        return Err(AsmError::new("PCSR is read-only"));
    }
    // The 68030 takes control alterable operands only. The 68851 takes what
    // MOVE would, except that a root pointer fits no register or immediate.
    let allowed = if cpu_level(cpu) > cpu_level("68020") && mmu.exists_on_68030() {
        CONTROL_ALT
    } else {
        let memory = CONTROL | APOSTINC | APREDEC;
        let any = match mmu.size {
            MmuRegSize::Quad => memory,
            _ => memory | DREG | AREG | IMM,
        };
        if to_mmu {
            any
        } else {
            any & !(PCDISP | PCINDEXED | IMM)
        }
    };
    let size = match (mmu.size, ea_op) {
        // `An` is listed for the byte registers too.
        (MmuRegSize::Byte, Operand::AddrReg(_)) => "w",
        (MmuRegSize::Byte, _) => "b",
        (MmuRegSize::Word, _) => "w",
        _ => "l",
    };
    let (mode, reg, ext_words) = encode_ea(ea_op, size, ext_pc, allowed, cpu)?;
    let ext = mmu.ext | (u16::from(!to_mmu) << 9) | (u16::from(fd) << 8);
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), ext];
    words.extend(ext_words);
    Ok(words)
}

impl MmuReg {
    fn exists_on_68030(self) -> bool {
        matches!(
            self.ext >> 10,
            0b010_000 | 0b010_010 | 0b010_011 | 0b011_000 | 0b000_010 | 0b000_011
        )
    }
}

/// Encode `PTESTR FC,<ea>,#level[,An]` / `PTESTW FC,<ea>,#level[,An]` (68851, 68030).
///
/// Extension word layout (verified against the M68000 PRM and real
/// reference output for `ptestr #2,(a0),#3`, `ptestw #2,(a0),#3`, and
/// `ptestr #2,(a0),#3,a1`): bits 15-13 = `100` (fixed group prefix), bits
/// 12-10 = level, bit 9 = R/W (0 = write/PTESTW, 1 = read/PTESTR), bit 8 =
/// A (1 if an address register is given), bits 7-5 = that register (0 if
/// none), bits 4-0 = FC field (`10XXX` for an immediate function code).
///
/// The previous version of this function implemented a different,
/// nonstandard single-operand-adjacent shape (`PTEST #level,<ea>`, opword
/// base `0xF040`) that matched neither this instruction's real syntax nor
/// its real encoding — replaced outright rather than patched.
pub fn enc_ptest(
    fc_field: u16,
    ea_op: &Operand,
    level: i64,
    an: Option<u8>,
    read: bool,
    ext_pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(ea_op, "l", ext_pc, CONTROL_ALT, cpu)?;
    let level = field3(level, "PTEST level")?;
    // Level 0 searches only the ATC; there is no descriptor address to
    // return in An.
    if level == 0 && an.is_some() {
        return Err(AsmError::new(
            "PTEST at level 0 cannot return an address register",
        ));
    }
    let rw: u16 = if read { 1 } else { 0 };
    let (a_bit, an_field) = match an {
        Some(n) => (1u16, n as u16),
        None => (0u16, 0u16),
    };
    let ext = (0b100 << 13) | (level << 10) | (rw << 9) | (a_bit << 8) | (an_field << 5) | fc_field;
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), ext];
    words.extend(ext_words);
    Ok(words)
}

/// Encode `PFLUSH #fc,#mask,<ea>` (68030): flush by function code and
/// effective address (mode `110`).
///
/// Extension word layout (verified against the M68000 PRM): bits 15-13 =
/// `001` (fixed group prefix), bits 12-10 = mode (`110` here, since an EA is
/// always supplied), bits 9-8 = 0, bits 7-5 = mask, bits 4-0 = FC field. The
/// FC field itself is 5 bits: `10XXX` for an immediate function code (`fc`'s
/// low 3 bits), matching the immediate-FC form of the assembler syntax.
///
/// `shared` is `PFLUSHS` (68851), which also flushes shared entries: bit 0
/// of the mode.
pub fn enc_pflush(
    fc_field: u16,
    mask: i64,
    ea_op: &Operand,
    shared: bool,
    ext_pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(ea_op, "l", ext_pc, CONTROL_ALT, cpu)?;
    let mask = fc_mask(mask, cpu)?;
    let ext = (0b001 << 13) | (0b110 << 10) | (u16::from(shared) << 10) | (mask << 5) | fc_field;
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), ext];
    words.extend(ext_words);
    Ok(words)
}

/// Encode the two-operand `PFLUSH #fc,#mask` (68030) — flush by function
/// code and mask, without an effective address.
///
/// Same fields as [`enc_pflush`], but the extension word's mode (bits
/// 12-10) is `100` rather than `110` and the opword carries no EA. This form was rejected
/// outright ("PFLUSH requires #fc,#mask,<ea>"), even though it is the
/// plain "flush these FC entries" spelling.
///
/// Reference encodings: `PFLUSH #0,#0` -> F000 3010,
/// `PFLUSH #2,#0` -> F000 3012, `PFLUSH #0,#4` -> F000 3090,
/// `PFLUSH #3,#7` -> F000 30F3.
pub fn enc_pflush_no_ea(
    fc_field: u16,
    mask: i64,
    shared: bool,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let mask = fc_mask(mask, cpu)?;
    let ext = (0b001 << 13) | (0b100 << 10) | (u16::from(shared) << 10) | (mask << 5) | fc_field;
    Ok(vec![0xF000, ext])
}

/// Encode `PLOADR/PLOADW #fc,<ea>` (68030): load an ATC entry (mode `000`
/// of the PFLUSH group, bit 9 = read). Verified against GNU as:
/// `ploadr #1,(a0)` is `F010 2211`.
pub fn enc_pload(
    fc_field: u16,
    ea_op: &Operand,
    read: bool,
    ext_pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(ea_op, "l", ext_pc, CONTROL_ALT, cpu)?;
    let ext = (0b001 << 13) | ((read as u16) << 9) | fc_field;
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), ext];
    words.extend(ext_words);
    Ok(words)
}

/// Encode PFLUSHA: flush all ATC entries. The 68030 form is mode `001` of
/// its PFLUSH group (no EA/FC/mask); the 68040 and 68060 have an instruction
/// of their own (opmode `11`, see [`enc_pflushan`]) and take the 68030 one
/// as an unimplemented F-line instruction.
///
/// verified against reference output: `F000 2400`. The previous
/// single-word `0xF010` was wrong on two counts — PFLUSHA needs the
/// extension word (mode `001` at bits 12-10, group prefix `001` at bits
/// 15-13), and `0xF010` isn't even a valid opword for it (`0x10` is the EA
/// mode/register field's contribution for a `(An)`-style operand, which
/// PFLUSHA doesn't take).
pub fn enc_pflusha(cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    if cpu_level(cpu) >= cpu_level("68040") {
        return Ok(vec![0xF500 | (0b11 << 3)]);
    }
    Ok(vec![0xF000, 0b001_001 << 10])
}

/// Encode PFLUSHAN (68040): flush all except global entries.
///
/// verified against reference output: `F510`. The 68040 PFLUSH
/// family shares base `0xF500` with a 2-bit opmode at bits 4-3 (`00`
/// PFLUSHN, `01` PFLUSH, `10` PFLUSHAN, `11` PFLUSHA) and register at bits
/// 2-0 — the previous `0xF018` didn't match any of these opmodes.
pub fn enc_pflushan(cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68040")?;
    Ok(vec![0xF500 | (0b10 << 3)])
}

/// Encode the single-An/(An)-operand MMU instructions: PFLUSHN, PLPAW, PLPAR.
///
/// PFLUSHN's base (0xF500, verified against reference output) is
/// part of the 68040 PFLUSH opmode family — see `enc_pflushan`'s docs.
/// PLPAW/PLPAR's bases (0xF588/0xF5C8) are unverified against any real
/// assembler or the PRM; treat them with caution.
pub fn enc_mmu_single_reg(
    base: u16,
    reg_op: &Operand,
    min_cpu: &str,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    // PFLUSH(N) (An) are 68040 forms, PLPAR/PLPAW 68060 ones.
    check_cpu(cpu, min_cpu)?;
    let reg = match reg_op {
        Operand::AddrReg(n) => *n,
        Operand::AddrRegIndirect(n) => *n,
        _ => return Err(AsmError::new("operand must be An or (An)")),
    };
    Ok(vec![base | (reg as u16)])
}

/// Encode LPSTOP #data (68060).
pub fn enc_lpstop(val: i64, cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68060")?;
    let mut words = vec![0xF800, 0x01C0];
    words.extend(crate::enc_flow::immediate_words(val, "w")?);
    Ok(words)
}

/// Encode a 68040 cache-invalidate/push instruction: `CINVL/P/A` or
/// `CPUSHL/P/A`.
///
/// Layout (verified against reference output for all eight
/// scope×unit combinations, e.g. `cinvl dc,(a0)`=F448, `cinvp dc,(a0)`
/// =F450, `cinva dc`=F458, `cpushl dc,(a0)`=F468): opword =
/// `0xF400 | (scope<<6) | (push<<5) | (unit<<3) | reg`, where scope is 2
/// bits (`01`=DC, `10`=IC, `11`=BC, matching the conventional `#1`/`#2`/
/// `#3` cache-select immediate), `push` is 0 for invalidate / 1 for push,
/// `unit` is 2 bits (`01`=Line, `10`=Page, `11`=All), and `reg` (bits 2-0)
/// only applies to the Line/Page forms (0 for the All forms, which take no
/// address register).
///
/// The previous version of this function ignored the cache-select
/// immediate and the address register entirely (CINVL/CINVP/CPUSHL/CPUSHP),
/// and CINVA/CPUSHA used an unrelated fixed opcode (`0xF420|reg`/
/// `0xF4A0|reg`) that didn't match any field in the real instruction —
/// replaced outright rather than patched.
fn enc_cache_op(push: bool, unit: u16, cache: i64, reg: u16, cpu: &str) -> Result<u16, AsmError> {
    check_cpu(cpu, "68040")?;
    let scope = crate::enc_flow::field(cache, 0..=3, "cache selection")?;
    let push_bit: u16 = if push { 1 } else { 0 };
    Ok(0xF400 | (scope << 6) | (push_bit << 5) | (unit << 3) | reg)
}

/// Encode `CINVL/CPUSHL <cache>,(An)`: invalidate/push a single cache line.
pub fn enc_cache_line_op(
    push: bool,
    cache: i64,
    an: &Operand,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    let reg = match an {
        Operand::AddrReg(n) => *n as u16,
        Operand::AddrRegIndirect(n) => *n as u16,
        _ => return Err(AsmError::new("cache op requires <cache>,(An)")),
    };
    Ok(vec![enc_cache_op(push, 0b01, cache, reg, cpu)?])
}

/// Encode `CINVP/CPUSHP <cache>,(An)`: invalidate/push a cache page.
pub fn enc_cache_page_op(
    push: bool,
    cache: i64,
    an: &Operand,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    let reg = match an {
        Operand::AddrReg(n) => *n as u16,
        Operand::AddrRegIndirect(n) => *n as u16,
        _ => return Err(AsmError::new("cache op requires <cache>,(An)")),
    };
    Ok(vec![enc_cache_op(push, 0b10, cache, reg, cpu)?])
}

/// Encode CINVA (68040): invalidate all cache lines in the given cache.
pub fn enc_cinva(cache: i64, cpu: &str) -> Result<Vec<u16>, AsmError> {
    Ok(vec![enc_cache_op(false, 0b11, cache, 0, cpu)?])
}

/// Encode CPUSHA (68040): push all cache lines in the given cache.
pub fn enc_cpusha(cache: i64, cpu: &str) -> Result<Vec<u16>, AsmError> {
    Ok(vec![enc_cache_op(true, 0b11, cache, 0, cpu)?])
}

/// Encode `PFLUSHR <ea>` (68851): invalidate the entries of the root
/// pointer at `<ea>`. Any memory operand but an immediate.
pub fn enc_pflushr(ea_op: &Operand, ext_pc: u32, cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(ea_op, "l", ext_pc, CONTROL | APOSTINC | APREDEC, cpu)?;
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), 0xA000];
    words.extend(ext_words);
    Ok(words)
}

/// Encode `PVALID VAL,<ea>` (`an` is `None`) or `PVALID An,<ea>` (68851).
pub fn enc_pvalid(
    an: Option<u8>,
    ea_op: &Operand,
    ext_pc: u32,
    cpu: &str,
) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(ea_op, "l", ext_pc, CONTROL_ALT, cpu)?;
    let ext = an.map_or(0x2800, |an| 0x2C00 | an as u16);
    let mut words = vec![0xF000 | ((mode as u16) << 3) | (reg as u16), ext];
    words.extend(ext_words);
    Ok(words)
}

/// Encode `PBcc target` (68851). 16-bit unless `.L` asks for more.
pub fn enc_pbcc(
    cc: u16,
    target: i64,
    pc_after_opword: u32,
    size: Option<&str>,
) -> Result<Vec<u16>, AsmError> {
    let disp = target - pc_after_opword as i64;
    if size == Some("l") {
        return Ok(vec![0xF0C0 | cc, (disp >> 16) as u16, disp as u16]);
    }
    Ok(vec![0xF080 | cc, disp16(disp, "PBcc")?])
}

/// Encode `PDBcc Dn,target` (68851). Like FDBcc, the displacement counts
/// from its own word.
pub fn enc_pdbcc(cc: u16, dn: u8, target: i64, pc_after_ext: u32) -> Result<Vec<u16>, AsmError> {
    let disp = disp16(target - pc_after_ext as i64, "PDBcc")?;
    Ok(vec![0xF048 | dn as u16, cc, disp])
}

fn disp16(disp: i64, what: &str) -> Result<u16, AsmError> {
    i16::try_from(disp)
        .map(|d| d as u16)
        .map_err(|_| AsmError::new(format!("{what} displacement out of range: {disp}")))
}

/// Encode `PScc <ea>` (68851).
pub fn enc_pscc(cc: u16, dst: &Operand, ext_pc: u32, cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    let (mode, reg, ext_words) = encode_ea(dst, "b", ext_pc, DATA_ALT, cpu)?;
    let mut words = vec![0xF040 | ((mode as u16) << 3) | (reg as u16), cc];
    words.extend(ext_words);
    Ok(words)
}

/// Encode `PTRAPcc`, `PTRAPcc.W #data` or `PTRAPcc.L #data` (68851).
pub fn enc_ptrapcc(cc: u16, imm: Option<(i64, &str)>) -> Result<Vec<u16>, AsmError> {
    let Some((value, size)) = imm else {
        return Ok(vec![0xF07C, cc]);
    };
    let (op, size) = if size == "l" {
        (0xF07B, "l")
    } else {
        (0xF07A, "w")
    };
    let mut words = vec![op, cc];
    words.extend(crate::enc_flow::immediate_words(value, size)?);
    Ok(words)
}

/// Encode `PSAVE <ea>` (68851): save MMU internal state.
///
/// Base opcode 0xF100 (bits 15-6 = `1111000100`), per the M68000 PRM
/// "PSAVE" instruction format and GNU as.
pub fn enc_psave(ea_op: &Operand, ext_pc: u32, cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    // Control alterable or predecrement (PRM PSAVE).
    let (mode, reg, ext_words) = encode_ea(ea_op, "b", ext_pc, CONTROL_ALT | APREDEC, cpu)?;
    let mut words = vec![0xF100 | ((mode as u16) << 3) | (reg as u16)];
    words.extend(ext_words);
    Ok(words)
}

/// Encode `PRESTORE <ea>` (68851): restore MMU internal state.
///
/// Base opcode 0xF140 (bits 15-6 = `1111000101`), per the M68000 PRM
/// "PRESTORE" instruction format and GNU as.
pub fn enc_prestore(ea_op: &Operand, ext_pc: u32, cpu: &str) -> Result<Vec<u16>, AsmError> {
    check_cpu(cpu, "68020")?;
    // Control or postincrement (PRM PRESTORE).
    let (mode, reg, ext_words) = encode_ea(ea_op, "b", ext_pc, CONTROL | APOSTINC, cpu)?;
    let mut words = vec![0xF140 | ((mode as u16) << 3) | (reg as u16)];
    words.extend(ext_words);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pmove_reg_to_ea() {
        // PMOVE TC,(A0) -- TC is the source (register-to-memory, R/W=1).
        // Verified against M68000 PRM: TC=0b010000<<10 | R/W(1)<<9 = 0x4200.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_pmove(&dst, mmu_reg("tc").unwrap(), false, false, 0, "68030").unwrap();
        assert_eq!(words, vec![0xF010, 0x4200]);
    }

    #[test]
    fn test_pmove_ea_to_reg() {
        // PMOVE (A0),TC -- TC is the destination (memory-to-register, R/W=0).
        // Verified against M68000 PRM: TC=0b010000<<10 | R/W(0)<<9 = 0x4000.
        let src = Operand::AddrRegIndirect(0);
        let words = enc_pmove(&src, mmu_reg("tc").unwrap(), true, false, 0, "68030").unwrap();
        assert_eq!(words, vec![0xF010, 0x4000]);
    }

    #[test]
    fn test_pmove_srp() {
        // PMOVE SRP,(A0) -- verified against M68000 PRM: SRP=0b010010<<10 |
        // R/W(1, register-to-memory)<<9 = 0x4A00.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_pmove(&dst, mmu_reg("srp").unwrap(), false, false, 0, "68030").unwrap();
        assert_eq!(words, vec![0xF010, 0x4A00]);
    }

    #[test]
    fn test_pmove_tt0() {
        // Verified against M68000 PRM: TT0's group
        // prefix+P-register is 0b000010, R/W=1 (register-to-memory) ->
        // ext = (0b000010<<10)|(1<<9) = 0x0A00.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_pmove(&dst, mmu_reg("tt0").unwrap(), false, false, 0, "68030").unwrap();
        assert_eq!(words, vec![0xF010, 0x0A00]);
    }

    #[test]
    fn test_ptestr_matches_reference() {
        // PTESTR #2,(A0),#3 -- verified against reference output:
        // F010 8E12.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_ptest(
            fc_immediate(2, "68030").unwrap(),
            &dst,
            3,
            None,
            true,
            0,
            "68030",
        )
        .unwrap();
        assert_eq!(words, vec![0xF010, 0x8E12]);
    }

    #[test]
    fn test_ptestw_matches_reference() {
        // PTESTW #2,(A0),#3 -- verified against reference output:
        // F010 8C12.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_ptest(
            fc_immediate(2, "68030").unwrap(),
            &dst,
            3,
            None,
            false,
            0,
            "68030",
        )
        .unwrap();
        assert_eq!(words, vec![0xF010, 0x8C12]);
    }

    #[test]
    fn test_ptestr_with_an_matches_reference() {
        // PTESTR #2,(A0),#3,A1 -- verified against reference encodings
        // output: F010 8F32.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_ptest(
            fc_immediate(2, "68030").unwrap(),
            &dst,
            3,
            Some(1),
            true,
            0,
            "68030",
        )
        .unwrap();
        assert_eq!(words, vec![0xF010, 0x8F32]);
    }

    #[test]
    fn test_pflush_matches_reference() {
        // PFLUSH #2,#3,(A0) -- verified against reference encodings
        // output: F010 3872.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_pflush(
            fc_immediate(2, "68030").unwrap(),
            3,
            &dst,
            false,
            0,
            "68030",
        )
        .unwrap();
        assert_eq!(words, vec![0xF010, 0x3872]);
    }

    #[test]
    fn test_pflusha_matches_reference() {
        // PFLUSHA -- verified against reference output: F000 2400.
        assert_eq!(enc_pflusha("68030").unwrap(), vec![0xF000, 0x2400]);
        assert_eq!(enc_pflusha("68040").unwrap(), vec![0xF518]);
        assert_eq!(enc_pflusha("68060").unwrap(), vec![0xF518]);
    }

    #[test]
    fn test_pflushan_matches_reference() {
        // PFLUSHAN -- verified against reference output: F510.
        assert_eq!(enc_pflushan("68040").unwrap(), vec![0xF510]);
    }

    #[test]
    fn test_pflushn_matches_reference() {
        // PFLUSHN (A0) -- verified against reference output: F500.
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_mmu_single_reg(0xF500, &dst, "68040", "68040").unwrap();
        assert_eq!(words, vec![0xF500]);
    }

    #[test]
    fn test_plpaw_reference_bytes() {
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_mmu_single_reg(0xF588, &dst, "68060", "68060").unwrap();
        assert_eq!(words, vec![0xF588]);
    }

    #[test]
    fn test_plpar_reference_bytes() {
        let dst = Operand::AddrRegIndirect(0);
        let words = enc_mmu_single_reg(0xF5C8, &dst, "68060", "68060").unwrap();
        assert_eq!(words, vec![0xF5C8]);
    }

    #[test]
    fn test_lpstop_reference_bytes() {
        let words = enc_lpstop(0x2700, "68060").unwrap();
        assert_eq!(words, vec![0xF800, 0x01C0, 0x2700]);
    }

    // Cache-line op tests below are all verified against real
    // reference output for `<cinvl|cinvp|cpushl|cpushp> <bc|ic|dc>,(a0)`
    // and `<cinva|cpusha> <bc|ic|dc>`. Cache scope: #1=DC, #2=IC, #3=BC.

    #[test]
    fn test_cinvl_dc_matches_reference() {
        let a0 = Operand::AddrRegIndirect(0);
        let words = enc_cache_line_op(false, 1, &a0, "68040").unwrap();
        assert_eq!(words, vec![0xF448]);
    }

    #[test]
    fn test_cinvp_dc_matches_reference() {
        let a0 = Operand::AddrRegIndirect(0);
        let words = enc_cache_page_op(false, 1, &a0, "68040").unwrap();
        assert_eq!(words, vec![0xF450]);
    }

    #[test]
    fn test_cpushl_dc_matches_reference() {
        let a0 = Operand::AddrRegIndirect(0);
        let words = enc_cache_line_op(true, 1, &a0, "68040").unwrap();
        assert_eq!(words, vec![0xF468]);
    }

    #[test]
    fn test_cpushp_dc_matches_reference() {
        let a0 = Operand::AddrRegIndirect(0);
        let words = enc_cache_page_op(true, 1, &a0, "68040").unwrap();
        assert_eq!(words, vec![0xF470]);
    }

    #[test]
    fn test_cinva_bc_matches_reference() {
        assert_eq!(enc_cinva(3, "68040").unwrap(), vec![0xF4D8]);
    }

    #[test]
    fn test_cpusha_bc_matches_reference() {
        assert_eq!(enc_cpusha(3, "68040").unwrap(), vec![0xF4F8]);
    }

    #[test]
    fn test_psave_reference_bytes() {
        let dst = Operand::AddrRegPreDec(0);
        assert_eq!(enc_psave(&dst, 0, "68030").unwrap(), vec![0xF120]);
    }

    #[test]
    fn test_prestore_reference_bytes() {
        let src = Operand::AddrRegPostInc(0);
        assert_eq!(enc_prestore(&src, 0, "68030").unwrap(), vec![0xF158]);
    }

    #[test]
    fn test_mmu_requires_68020() {
        let a0 = Operand::AddrRegIndirect(0);
        assert!(enc_pmove(&a0, mmu_reg("tc").unwrap(), false, false, 0, "68010").is_err());
        assert!(
            enc_ptest(
                fc_immediate(0, "68030").unwrap(),
                &a0,
                0,
                None,
                true,
                0,
                "68010"
            )
            .is_err()
        );
    }

    #[test]
    fn test_lpstop_requires_68060() {
        assert!(enc_lpstop(0, "68040").is_err());
    }

    #[test]
    fn test_cache_ops_require_68040() {
        let a0 = Operand::AddrRegIndirect(0);
        assert!(enc_cinva(3, "68030").is_err());
        assert!(enc_cache_line_op(false, 1, &a0, "68030").is_err());
    }
}
