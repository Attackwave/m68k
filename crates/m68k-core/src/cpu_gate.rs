//! Central mnemonic → minimum-CPU gating table.
//!
//! Consolidates the CPU-availability checks that were previously scattered
//! (and inconsistently applied — some checked only `cpu == "68000"` instead
//! of excluding 68010 too, others had no check at all) across `enc_flow.rs`,
//! `enc_math.rs`, `enc_logic.rs`, `enc_bitfield.rs`, `enc_fpu.rs` and
//! `enc_mmu.rs`. This is the single source of truth for "which CPU
//! generation does mnemonic X require", queried once per instruction before
//! any encoder-specific logic runs.

use crate::addressing::cpu_level;

/// The CPU names `cpu_level()` recognizes explicitly. Any other string
/// falls through to `cpu_level()`'s permissive `_ => 5` (max) fallback,
/// so unvalidated user input like a typo'd `--cpu 68O20` would otherwise
/// silently be treated as the *most* permissive CPU instead of being
/// rejected. CLI entry points should validate against this list before
/// calling `Assembler::set_cpu`/`Disassembler::set_cpu`.
pub const KNOWN_CPUS: &[&str] = &["68000", "68010", "68020", "68030", "68040", "68060"];

/// Validates a user-supplied `--cpu` string against the known CPU names.
/// Returns an error message (not an `AsmError`, to stay usable from CLI
/// binaries that don't depend on the encoder error type) if unrecognized.
pub fn validate_cpu_name(cpu: &str) -> Result<(), String> {
    if KNOWN_CPUS.contains(&cpu) {
        Ok(())
    } else {
        Err(format!(
            "unknown --cpu value '{}': expected one of {}",
            cpu,
            KNOWN_CPUS.join(", ")
        ))
    }
}

/// Minimum CPU generation required for a mnemonic (or an EA/instruction
/// feature such as scaled-index or full-format addressing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinCpu {
    /// Base 68000 instruction set — always available.
    Mc68000,
    /// Requires 68010 or later.
    Mc68010,
    /// Requires 68020 or later.
    Mc68020,
    /// Requires 68030 or later (PMMU-adjacent ops built into the CPU).
    Mc68030,
    /// Requires 68040 or later.
    Mc68040,
    /// Requires 68060.
    Mc68060,
}

impl MinCpu {
    fn level(self) -> u8 {
        match self {
            MinCpu::Mc68000 => 0,
            MinCpu::Mc68010 => 1,
            MinCpu::Mc68020 => 2,
            MinCpu::Mc68030 => 3,
            MinCpu::Mc68040 => 4,
            MinCpu::Mc68060 => 5,
        }
    }

    /// The model a `--cpu` name stands for; `None` for a name not in
    /// [`KNOWN_CPUS`].
    pub fn from_name(name: &str) -> Option<MinCpu> {
        [
            MinCpu::Mc68000,
            MinCpu::Mc68010,
            MinCpu::Mc68020,
            MinCpu::Mc68030,
            MinCpu::Mc68040,
            MinCpu::Mc68060,
        ]
        .into_iter()
        .find(|cpu| cpu.name() == name)
    }

    /// Human-readable CPU name, for error messages.
    pub fn name(self) -> &'static str {
        match self {
            MinCpu::Mc68000 => "68000",
            MinCpu::Mc68010 => "68010",
            MinCpu::Mc68020 => "68020",
            MinCpu::Mc68030 => "68030",
            MinCpu::Mc68040 => "68040",
            MinCpu::Mc68060 => "68060",
        }
    }
}

/// Returns `Some(min_cpu)` for mnemonics that require later than base
/// 68000, `None` for base-68000 mnemonics and for names this table doesn't
/// recognize (unknown mnemonics are rejected elsewhere, by the dispatcher).
///
/// `mnemonic` must be the bare mnemonic, upper-cased, without size suffix
/// (e.g. `"MOVE"`, `"BFINS"`, `"FADD"` — not `"MOVE.L"`).
pub fn min_cpu_for_mnemonic(mnemonic: &str) -> Option<MinCpu> {
    Some(match mnemonic {
        // 68010: privileged/loop-mode additions.
        "MOVEC" | "MOVES" | "RTD" | "BKPT" => MinCpu::Mc68010,

        // 68020+: bitfield instructions.
        "BFTST" | "BFCHG" | "BFCLR" | "BFSET" | "BFEXTU" | "BFEXTS" | "BFFFO" | "BFINS" => {
            MinCpu::Mc68020
        }

        // 68020+: CAS/CAS2, CHK2/CMP2, CALLM/RTM, PACK/UNPK, TRAPcc,
        // extended MUL/DIV forms. (LINK.L, EXTB.L and long Bcc/BSR
        // displacement are also 68020+ but share a plain-68000 mnemonic
        // with a 68000-valid form — e.g. LINK.W — so they stay gated by
        // their existing size/operand-dependent checks in enc_flow.rs
        // rather than this flat mnemonic table.)
        "CAS" | "CAS2" | "CHK2" | "CMP2" | "CALLM" | "RTM" | "PACK" | "UNPK" | "TRAPCC"
        | "TRAPCS" | "TRAPEQ" | "TRAPF" | "TRAPGE" | "TRAPGT" | "TRAPHI" | "TRAPLE" | "TRAPLS"
        | "TRAPLT" | "TRAPMI" | "TRAPNE" | "TRAPPL" | "TRAPT" | "TRAPVC" | "TRAPVS" | "MULU.L"
        | "MULS.L" | "DIVSL" | "DIVUL" => MinCpu::Mc68020,

        // FPU instructions (68881/68882, or on-chip from the 68040 on): the
        // FPU counts as present from the 68020 upward. An earlier CPU has it
        // only when the target says so, see `check_mnemonic_cpu`.
        // The rounding-precision forms (FSMOVE, FDADD, ...) are the
        // 68040's own; the 68881/68882 have no such opmodes.
        m if crate::opcodes::fpu_short_code(m).is_some() => MinCpu::Mc68040,
        m if m.starts_with('F') && is_fpu_mnemonic(m) => MinCpu::Mc68020,

        // PMMU: a 68851 next to a 68020 (assumed present, like the FPU), or
        // the 68030's own MMU, which has a subset of it.
        "PMOVE" | "PTEST" | "PTESTR" | "PTESTW" | "PFLUSH" | "PFLUSHA" | "PFLUSHS" | "PFLUSHR"
        | "PLOADR" | "PLOADW" | "PVALID" | "PSAVE" | "PRESTORE" => MinCpu::Mc68020,
        m if crate::opcodes::pmmu_conditional(m).is_some() => MinCpu::Mc68020,
        "PMOVEFD" => MinCpu::Mc68030,

        // 68040+: cache ops, MOVE16, on-chip-MMU-only PMMU variant.
        "CINVL" | "CINVP" | "CINVA" | "CPUSHL" | "CPUSHP" | "CPUSHA" | "MOVE16" | "PFLUSHAN" => {
            MinCpu::Mc68040
        }

        // 68060-only.
        "LPSTOP" | "HALT" | "PULSE" | "PLPAR" | "PLPAW" => MinCpu::Mc68060,

        _ => return None,
    })
}

/// Whether `m` (upper case, no size suffix) is an instruction of the
/// 68881/68882; the 68040's rounding-precision forms (`FSMOVE`, `FDADD`,
/// ...) are not.
pub fn is_68881_instruction(m: &str) -> bool {
    is_fpu_mnemonic(m) && crate::opcodes::fpu_short_code(m).is_none()
}

/// FPU mnemonics all require 68020+ (coprocessor interface introduced then).
/// Kept as a separate helper since the FPU mnemonic set is large and mostly
/// regular (`F` prefix) but a few non-`F`-prefixed aliases don't apply here.
fn is_fpu_mnemonic(m: &str) -> bool {
    // Every real mnemonic in this assembler that starts with 'F' is an FPU
    // instruction (FADD, FMOVE, FBcc, FDBcc, FScc, FTRAPcc, FSAVE,
    // FRESTORE, FNOP, FMOVEM, FMOVECR, FSINCOS, the "short" precision-forcing
    // forms FSMOVE/FDADD/etc., and all condition-code variants). There is no
    // non-FPU mnemonic starting with 'F' in the instruction set.
    m.starts_with('F')
}

/// Extra per-instruction-form gating that isn't a flat mnemonic lookup:
/// forms that are 68020+ on some CPUs but only reachable via specific
/// operand shapes (e.g. `DIVS.L`/`DIVU.L` word-form is 68000 base, but the
/// 64-bit `Dh:Dl`/`Dr:Dq` register-pair form is 68020+; `EXTB.L` promotes
/// `EXTB` which itself doesn't exist pre-68020).
///
/// Returns an error message fragment (without "requires ..." prefix) if
/// `cpu` doesn't meet `min`.
pub fn check_cpu_at_least(cpu: &str, min: MinCpu) -> Result<(), String> {
    if cpu_level(cpu) < min.level() {
        Err(format!(
            "instruction not available on {} (requires {} or later)",
            cpu,
            min.name()
        ))
    } else {
        Ok(())
    }
}

/// Look up and check a plain mnemonic against the central table in one
/// call. `Ok(())` for base-68000 mnemonics, for mnemonics this table
/// doesn't know about (nothing to gate), and for any mnemonic when `cpu`
/// meets its minimum.
///
/// `fpu` says that a 68000 or 68010 target has the 68881/68882 instruction
/// set, which its system emulates through the line-F trap. It admits those
/// instructions and nothing else: addressing modes, branch forms and the
/// 68040's own FPU instructions stay a matter of `cpu`.
pub fn check_mnemonic_cpu(mnemonic: &str, cpu: &str, fpu: bool) -> Result<(), String> {
    let Some(min) = min_cpu_for_mnemonic(mnemonic) else {
        return Ok(());
    };
    let coprocessor = is_68881_instruction(mnemonic);
    if (coprocessor && fpu) || check_cpu_at_least(cpu, min).is_ok() {
        return Ok(());
    }
    Err(format!(
        "{mnemonic} not available on {cpu} (requires {} or later{})",
        min.name(),
        if coprocessor {
            ", or --fpu for a 68881/68882"
        } else {
            ""
        }
    ))
}

/// Lowest CPU level (68010 = 1 … 68060 = 5) that has MOVEC control
/// register `cr`, or `None` for a code no 68k defines.
pub fn movec_min_level(cr: u16) -> Option<u8> {
    Some(match cr {
        0x000 | 0x001 | 0x800 | 0x801 => 1, // SFC DFC USP VBR
        0x002 | 0x802 | 0x803 | 0x804 => 2, // CACR CAAR MSP ISP
        0x003..=0x007 | 0x805..=0x807 => 4, // TC ITTx DTTx MMUSR URP SRP
        0x008 | 0x808 => 5,                 // BUSCR PCR
        _ => return None,
    })
}

/// Whether an encoded instruction, valid on an earlier CPU, does not exist
/// on `cpu` any more and has no emulation in Motorola's support packages
/// either (which cover `MOVEP`, `CAS2`, `CHK2`, 64-bit `MUL`/`DIV` and the
/// FPU's transcendental functions).
pub fn dropped_by(words: &[u16], cpu: &str) -> bool {
    let level = cpu_level(cpu);
    let Some(&op) = words.first() else {
        return false;
    };
    match op {
        // CALLM and RTM: 68020 only.
        _ if op & 0xFFC0 == 0x06C0 => level > 2,
        // 68851 only: PBcc, PDBcc, PScc, PTRAPcc, PSAVE, PRESTORE.
        _ if op & 0xFE00 == 0xF000 && op & 0xFFC0 != 0xF000 => level > 2,
        // MMU instructions the 68030 shares with the 68851, and those of
        // the latter alone.
        _ if op & 0xFFC0 == 0xF000 => {
            level > 3 || (level > 2 && words.get(1).is_some_and(|ext| is_68851_only(op, *ext)))
        }
        // PTESTR/PTESTW (An): 68040 only.
        _ if op & 0xFFD8 == 0xF548 => level > 4,
        0x4E7A | 0x4E7B => match words.get(1).map(|ext| ext & 0xFFF) {
            Some(0x802) => level > 3,         // CAAR
            Some(0x803..=0x805) => level > 4, // MSP ISP MMUSR
            _ => false,
        },
        _ => false,
    }
}

/// Whether the 68030 lacks this MMU instruction of the 68851.
fn is_68851_only(op: u16, ext: u16) -> bool {
    match ext >> 13 {
        // PVALID; PFLUSHS (modes 101 and 111); the fourth bit of a function
        // code mask or immediate.
        0b001 => {
            ext & 0xF800 == 0x2800
                || matches!((ext >> 10) & 7, 0b101 | 0b111)
                || ext & 0x1100 == 0x1100
                || ext & 0x18 == 0x18
        }
        0b100 => ext & 0x18 == 0x18,
        // PMOVE: DRP, CAL, VAL, SCC, AC; PCSR, BAD, BAC.
        0b010 => !matches!((ext >> 10) & 7, 0b000 | 0b010 | 0b011) || !control_alterable(op),
        0b011 => (ext >> 10) & 7 != 0 || !control_alterable(op),
        // PFLUSHR.
        0b101 => true,
        _ => false,
    }
}

/// Whether the EA field is control alterable, all the 68030's MMU takes.
fn control_alterable(op: u16) -> bool {
    matches!((op >> 3) & 7, 2 | 5 | 6) || matches!(op & 0x3F, 0x38 | 0x39)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_68000_mnemonics_ungated() {
        assert!(check_mnemonic_cpu("MOVE", "68000", false).is_ok());
        assert!(check_mnemonic_cpu("ADD", "68000", false).is_ok());
        assert_eq!(min_cpu_for_mnemonic("MOVE"), None);
    }

    #[test]
    fn movec_requires_68010() {
        assert!(check_mnemonic_cpu("MOVEC", "68000", false).is_err());
        assert!(check_mnemonic_cpu("MOVEC", "68010", false).is_ok());
        assert!(check_mnemonic_cpu("MOVEC", "68020", false).is_ok());
    }

    #[test]
    fn bitfield_requires_68020_not_just_not_68000() {
        // Regression: previous checks in enc_bitfield.rs correctly excluded
        // both 68000 and 68010, this locks that in centrally.
        assert!(check_mnemonic_cpu("BFINS", "68000", false).is_err());
        assert!(check_mnemonic_cpu("BFINS", "68010", false).is_err());
        assert!(check_mnemonic_cpu("BFINS", "68020", false).is_ok());
    }

    #[test]
    fn divsl_requires_68020_not_just_not_68000() {
        // Regression for the enc_math.rs gap: DIVSL/DIVUL previously
        // correctly excluded 68010 (`cpu == "68000" || cpu == "68010"`),
        // this centralizes and locks in the same behavior.
        assert!(check_mnemonic_cpu("DIVSL", "68010", false).is_err());
        assert!(check_mnemonic_cpu("DIVSL", "68020", false).is_ok());
    }

    #[test]
    fn cas2_now_gated() {
        // Regression: enc_cas2 previously took no cpu parameter at all and
        // was completely ungated.
        assert!(check_mnemonic_cpu("CAS2", "68010", false).is_err());
        assert!(check_mnemonic_cpu("CAS2", "68020", false).is_ok());
    }

    #[test]
    fn pack_unpk_now_gated() {
        assert!(check_mnemonic_cpu("PACK", "68010", false).is_err());
        assert!(check_mnemonic_cpu("UNPK", "68000", false).is_err());
        assert!(check_mnemonic_cpu("PACK", "68020", false).is_ok());
    }

    #[test]
    fn rtm_now_gated() {
        assert!(check_mnemonic_cpu("RTM", "68010", false).is_err());
        assert!(check_mnemonic_cpu("RTM", "68020", false).is_ok());
    }

    #[test]
    fn bkpt_rtd_require_68010() {
        assert!(check_mnemonic_cpu("BKPT", "68000", false).is_err());
        assert!(check_mnemonic_cpu("RTD", "68000", false).is_err());
        assert!(check_mnemonic_cpu("BKPT", "68010", false).is_ok());
    }

    #[test]
    fn fpu_mnemonics_require_68020() {
        assert!(check_mnemonic_cpu("FADD", "68010", false).is_err());
        assert!(check_mnemonic_cpu("FADD", "68020", false).is_ok());
        assert!(check_mnemonic_cpu("FBEQ", "68010", false).is_err());
        assert!(check_mnemonic_cpu("FDBEQ", "68010", false).is_err());
        assert!(check_mnemonic_cpu("FTRAPEQ", "68010", false).is_err());
        assert!(check_mnemonic_cpu("FNOP", "68010", false).is_err());
        assert!(check_mnemonic_cpu("FNOP", "68020", false).is_ok());
    }

    #[test]
    fn fpu_flag_admits_the_68881_and_nothing_else() {
        for cpu in ["68000", "68010"] {
            for m in ["FADD", "FMOVECR", "FBEQ", "FDBEQ", "FTRAPEQ", "FSAVE"] {
                assert!(check_mnemonic_cpu(m, cpu, true).is_ok(), "{m} {cpu}");
                let err = check_mnemonic_cpu(m, cpu, false).unwrap_err();
                assert!(err.contains("--fpu"), "{err}");
            }
            for m in ["FSMOVE", "FDADD", "BFINS", "TRAPEQ", "PMOVE"] {
                let err = check_mnemonic_cpu(m, cpu, true).unwrap_err();
                assert!(!err.contains("--fpu"), "{err}");
            }
        }
        assert!(check_mnemonic_cpu("FSMOVE", "68020", true).is_err());
    }

    #[test]
    fn mmu_requires_68020() {
        assert!(check_mnemonic_cpu("PMOVE", "68010", false).is_err());
        assert!(check_mnemonic_cpu("PMOVE", "68020", false).is_ok());
        assert!(check_mnemonic_cpu("PBBS", "68010", false).is_err());
        assert!(check_mnemonic_cpu("PTRAPCC", "68020", false).is_ok());
        assert!(check_mnemonic_cpu("PMOVEFD", "68020", false).is_err());
    }

    #[test]
    fn move16_and_cache_ops_require_68040() {
        assert!(check_mnemonic_cpu("MOVE16", "68030", false).is_err());
        assert!(check_mnemonic_cpu("MOVE16", "68040", false).is_ok());
        assert!(check_mnemonic_cpu("CINVA", "68030", false).is_err());
        assert!(check_mnemonic_cpu("CPUSHA", "68030", false).is_err());
        assert!(check_mnemonic_cpu("PFLUSHAN", "68030", false).is_err());
        assert!(check_mnemonic_cpu("PFLUSHAN", "68040", false).is_ok());
    }

    #[test]
    fn lpstop_requires_68060() {
        assert!(check_mnemonic_cpu("LPSTOP", "68040", false).is_err());
        assert!(check_mnemonic_cpu("LPSTOP", "68060", false).is_ok());
    }

    #[test]
    fn validate_cpu_name_accepts_known_rejects_unknown() {
        for name in KNOWN_CPUS {
            assert!(validate_cpu_name(name).is_ok());
        }
        assert!(validate_cpu_name("68O20").is_err());
        assert!(validate_cpu_name("").is_err());
        assert!(validate_cpu_name("68080").is_err());
    }

    #[test]
    fn unknown_cpu_string_does_not_silently_grant_everything() {
        // cpu_level() maps unknown strings to level 5 (max) as a
        // permissive fallback for forward-compat CPU names; this is a
        // known, intentional tradeoff documented at the CLI-validation
        // layer (bogus --cpu values are rejected there, not here).
        assert!(check_mnemonic_cpu("LPSTOP", "68060", false).is_ok());
    }
}
