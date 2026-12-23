//! Documentation of the instructions only some CPU models have, and of the
//! rarer ones of the 68000: decimal arithmetic, system control, bit fields,
//! caches, MMU and FPU.

use super::op_docs::{CcrFlags, FlagEffect, OpcodeDoc};
use m68k_core::cpu_gate::{MinCpu, min_cpu_for_mnemonic};
use m68k_core::cycles::is_fp_condition;
use m68k_core::opcodes::pmmu_conditional;

const DECIMAL: CcrFlags = CcrFlags::new(
    FlagEffect::Modified,
    FlagEffect::Undefined,
    FlagEffect::Modified,
    FlagEffect::Undefined,
    FlagEffect::Modified,
);
const ALL_SET: CcrFlags = CcrFlags::new(
    FlagEffect::Modified,
    FlagEffect::Modified,
    FlagEffect::Modified,
    FlagEffect::Modified,
    FlagEffect::Modified,
);
const CHECK: CcrFlags = CcrFlags::new(
    FlagEffect::Unchanged,
    FlagEffect::Modified,
    FlagEffect::Undefined,
    FlagEffect::Undefined,
    FlagEffect::Undefined,
);
const BOUNDS: CcrFlags = CcrFlags::new(
    FlagEffect::Unchanged,
    FlagEffect::Undefined,
    FlagEffect::Modified,
    FlagEffect::Undefined,
    FlagEffect::Modified,
);
const NONE: CcrFlags = CcrFlags::none();
const LOGIC: CcrFlags = CcrFlags::standard_logic();

/// Mnemonic, title, summary, syntax, sizes, condition codes.
type Entry = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    CcrFlags,
);

const PFLUSH_040: &[&str] = &["PFLUSH (An)", "PFLUSHN (An)", "PFLUSHA", "PFLUSHAN"];

#[rustfmt::skip]
static ENTRIES: &[Entry] = &[
    // 68000
    ("abcd", "Add Decimal with Extend", "Adds two packed BCD bytes and the X flag. Z is only cleared, never set.", &["ABCD Dy,Dx", "ABCD -(Ay),-(Ax)"], &[".B"], DECIMAL),
    ("sbcd", "Subtract Decimal with Extend", "Subtracts a packed BCD byte and the X flag. Z is only cleared, never set.", &["SBCD Dy,Dx", "SBCD -(Ay),-(Ax)"], &[".B"], DECIMAL),
    ("nbcd", "Negate Decimal with Extend", "Subtracts a packed BCD byte and the X flag from zero.", &["NBCD <ea>"], &[".B"], DECIMAL),
    ("tas", "Test and Set an Operand", "Tests a byte and sets its bit 7 in one indivisible bus cycle. Not usable on Amiga chip RAM.", &["TAS <ea>"], &[".B"], LOGIC),
    ("chk", "Check Register Against Bounds", "Traps through vector 6 if Dn is below 0 or above the operand. `.L` needs a 68020.", &["CHK.<size> <ea>,Dn"], &[".W", ".L"], CHECK),
    ("stop", "Load Status Register and Stop", "Privileged. Loads SR and waits for an interrupt, trace or reset.", &["STOP #<data>"], &[""], ALL_SET),
    ("reset", "Reset External Devices", "Privileged. Asserts the reset line; the CPU state is unchanged.", &["RESET"], &[""], NONE),
    // 68010
    ("rtd", "Return and Deallocate", "Returns from a subroutine and removes its parameters from the stack.", &["RTD #<displacement>"], &[""], NONE),
    ("bkpt", "Breakpoint", "Runs a breakpoint acknowledge cycle, then takes the illegal instruction exception.", &["BKPT #<data>"], &[""], NONE),
    // 68020
    ("bftst", "Test Bit Field", "Sets the flags from a bit field of 1 to 32 bits.", &["BFTST <ea>{offset:width}"], &[""], LOGIC),
    ("bfchg", "Test Bit Field and Change", "Sets the flags from a bit field, then inverts it.", &["BFCHG <ea>{offset:width}"], &[""], LOGIC),
    ("bfclr", "Test Bit Field and Clear", "Sets the flags from a bit field, then clears it.", &["BFCLR <ea>{offset:width}"], &[""], LOGIC),
    ("bfset", "Test Bit Field and Set", "Sets the flags from a bit field, then sets it to ones.", &["BFSET <ea>{offset:width}"], &[""], LOGIC),
    ("bfextu", "Extract Bit Field Unsigned", "Loads a zero-extended bit field into Dn.", &["BFEXTU <ea>{offset:width},Dn"], &[""], LOGIC),
    ("bfexts", "Extract Bit Field Signed", "Loads a sign-extended bit field into Dn.", &["BFEXTS <ea>{offset:width},Dn"], &[""], LOGIC),
    ("bfffo", "Find First One in Bit Field", "Loads the offset of the most significant one bit, or offset plus width if there is none.", &["BFFFO <ea>{offset:width},Dn"], &[""], LOGIC),
    ("bfins", "Insert Bit Field", "Stores the low bits of Dn in a bit field.", &["BFINS Dn,<ea>{offset:width}"], &[""], LOGIC),
    ("chk2", "Check Register Against Two Bounds", "Traps through vector 6 if Rn is outside the pair of bounds at the operand.", &["CHK2.<size> <ea>,Rn"], &[".B", ".W", ".L"], BOUNDS),
    ("pack", "Pack BCD", "Packs two unpacked BCD digits into one byte after adding an adjustment.", &["PACK -(Ax),-(Ay),#<adjustment>", "PACK Dx,Dy,#<adjustment>"], &[""], NONE),
    ("unpk", "Unpack BCD", "Expands a packed BCD byte to two bytes and adds an adjustment.", &["UNPK -(Ax),-(Ay),#<adjustment>", "UNPK Dx,Dy,#<adjustment>"], &[""], NONE),
    ("divul", "Unsigned Divide Long", "Divides 32 bits by 32 bits: remainder in Dr, quotient in Dq.", &["DIVUL.L <ea>,Dr:Dq"], &[".L"], LOGIC),
    ("divsl", "Signed Divide Long", "Divides 32 bits by 32 bits: remainder in Dr, quotient in Dq.", &["DIVSL.L <ea>,Dr:Dq"], &[".L"], LOGIC),
    ("callm", "Call Module", "Calls a module through its descriptor. 68020 only; later CPUs do not have it.", &["CALLM #<data>,<ea>"], &[""], NONE),
    ("rtm", "Return from Module", "Returns from a module called with CALLM. 68020 only.", &["RTM Rn"], &[""], ALL_SET),
    // MMU
    ("pmove", "Move MMU Register", "Privileged. Moves an MMU register to or from memory. 68851 and 68030; the 68040 and 68060 use MOVEC.", &["PMOVE <MMU register>,<ea>", "PMOVE <ea>,<MMU register>"], &[".B", ".W", ".L", ".D"], NONE),
    ("pmovefd", "Move to MMU Register, Flush Disabled", "Privileged. PMOVE to a root pointer or TC without flushing the translation cache. 68030.", &["PMOVEFD <ea>,<MMU register>"], &[".L", ".D"], NONE),
    ("pflush", "Flush Translation Cache Entries", "Privileged. By function code (and address) on a 68851 or 68030, by address from the 68040 on.", &["PFLUSH <fc>,#<mask>", "PFLUSH <fc>,#<mask>,<ea>", "PFLUSH (An)"], &[""], NONE),
    ("pflushn", "Flush Nonglobal Translation Cache Entries", "Privileged. Flushes the entry for an address unless it is global.", PFLUSH_040, &[""], NONE),
    ("pflusha", "Flush the Entire Translation Cache", "Privileged. Encoded differently on the 68040 and 68060 than before.", &["PFLUSHA"], &[""], NONE),
    ("pflushan", "Flush All Nonglobal Entries", "Privileged. Flushes all translation cache entries that are not global.", PFLUSH_040, &[""], NONE),
    ("pflushs", "Flush Shared Entries", "Privileged. PFLUSH that includes entries shared globally. 68851 only.", &["PFLUSHS <fc>,#<mask>", "PFLUSHS <fc>,#<mask>,<ea>"], &[""], NONE),
    ("pflushr", "Flush Root Pointer Entries", "Privileged. Flushes the entries of the task with this root pointer. 68851 only.", &["PFLUSHR <ea>"], &[""], NONE),
    ("ploadr", "Load Translation for Reading", "Privileged. Searches the tables and loads the entry as for a read. 68851 and 68030.", &["PLOADR <fc>,<ea>"], &[""], NONE),
    ("ploadw", "Load Translation for Writing", "Privileged. Searches the tables and loads the entry as for a write. 68851 and 68030.", &["PLOADW <fc>,<ea>"], &[""], NONE),
    ("ptestr", "Test an Address for Reading", "Privileged. Reports the translation of an address in the MMU status register.", &["PTESTR <fc>,<ea>,#<level>[,An]", "PTESTR (An)"], &[""], NONE),
    ("ptestw", "Test an Address for Writing", "Privileged. Reports the translation of an address in the MMU status register.", &["PTESTW <fc>,<ea>,#<level>[,An]", "PTESTW (An)"], &[""], NONE),
    ("pvalid", "Validate a Pointer", "Traps if the operand's access level is more privileged than VAL or An. 68851 only.", &["PVALID VAL,<ea>", "PVALID An,<ea>"], &[".L"], NONE),
    ("psave", "Save MMU State", "Privileged. Saves the internal state of the 68851.", &["PSAVE <ea>"], &[""], NONE),
    ("prestore", "Restore MMU State", "Privileged. Restores the internal state of the 68851.", &["PRESTORE <ea>"], &[""], NONE),
    // 68040
    ("move16", "Move 16-Byte Block", "Copies one aligned 16-byte line with burst transfers.", &["MOVE16 (Ax)+,(Ay)+", "MOVE16 (xxx).L,(An)[+]", "MOVE16 (An)[+],(xxx).L"], &[""], NONE),
    ("cinvl", "Invalidate Cache Line", "Privileged. Discards the line without writing dirty data back.", &["CINVL <caches>,(An)"], &[""], NONE),
    ("cinvp", "Invalidate Cache Page", "Privileged. Discards the lines of a page without writing dirty data back.", &["CINVP <caches>,(An)"], &[""], NONE),
    ("cinva", "Invalidate Entire Cache", "Privileged. Discards all lines without writing dirty data back.", &["CINVA <caches>"], &[""], NONE),
    ("cpushl", "Push and Invalidate Cache Line", "Privileged. Writes the line back if dirty, then invalidates it.", &["CPUSHL <caches>,(An)"], &[""], NONE),
    ("cpushp", "Push and Invalidate Cache Page", "Privileged. Writes the dirty lines of a page back, then invalidates them.", &["CPUSHP <caches>,(An)"], &[""], NONE),
    ("cpusha", "Push and Invalidate Entire Cache", "Privileged. Writes all dirty lines back, then invalidates them.", &["CPUSHA <caches>"], &[""], NONE),
    // 68060
    ("lpstop", "Low-Power Stop", "Privileged. Loads SR and stops the CPU in its low-power state.", &["LPSTOP #<data>"], &[".W"], ALL_SET),
    ("plpar", "Load Physical Address for Reading", "Privileged. Replaces the logical address in An by its physical address.", &["PLPAR (An)"], &[""], NONE),
    ("plpaw", "Load Physical Address for Writing", "Privileged. Replaces the logical address in An by its physical address.", &["PLPAW (An)"], &[""], NONE),
    ("halt", "Halt the CPU", "Privileged. Stops the CPU for a debugger until it is told to go on.", &["HALT"], &[""], NONE),
    ("pulse", "Pulse the Status Pins", "Shows a marker on the processor status pins, for a logic analyzer.", &["PULSE"], &[""], NONE),
    // FPU
    ("fmove", "Move Floating-Point Data", "Converts to extended precision when loading and to the given format when storing.", &["FMOVE.<fmt> <ea>,FPn", "FMOVE.<fmt> FPm,<ea>", "FMOVE.L <ea>,FPcr", "FMOVE.P FPm,<ea>{k}"], FP_SIZES, NONE),
    ("fmovem", "Move Multiple Floating-Point Registers", "Moves data registers as 12-byte extended values, or control registers.", &["FMOVEM.X <list>,<ea>", "FMOVEM.X <ea>,<list>", "FMOVEM.L <control list>,<ea>"], &[".X", ".L"], NONE),
    ("fmovecr", "Move Constant ROM", "Loads a constant such as pi, e or a power of ten. Emulated from the 68040 on.", &["FMOVECR.X #<offset>,FPn"], &[".X"], NONE),
    ("fsincos", "Simultaneous Sine and Cosine", "Computes both. Emulated from the 68040 on.", &["FSINCOS.<fmt> <ea>,FPc:FPs"], FP_SIZES, NONE),
    ("ftst", "Test Floating-Point Operand", "Sets the FPU condition codes from the operand.", &["FTST.<fmt> <ea>", "FTST.X FPm"], FP_SIZES, NONE),
    ("fnop", "Floating-Point No Operation", "Waits for the FPU and pending exceptions.", &["FNOP"], &[""], NONE),
    ("fsave", "Save FPU State", "Privileged. Saves the internal state, not the registers.", &["FSAVE <ea>"], &[""], NONE),
    ("frestore", "Restore FPU State", "Privileged. Restores the internal state; a null frame resets the FPU.", &["FRESTORE <ea>"], &[""], NONE),
];

const FP_SIZES: &[&str] = &[".B", ".W", ".L", ".S", ".D", ".X", ".P"];
const MONADIC: &[&str] = &["F<op>.<fmt> <ea>,FPn", "F<op>.X FPm,FPn", "F<op>.X FPn"];
const DYADIC: &[&str] = &["F<op>.<fmt> <ea>,FPn", "F<op>.X FPm,FPn"];
const EMULATED: &str =
    "Done by the 68881/68882; the 68040 and 68060 leave it to emulation software.";
const HARDWARE: &str = "The result is rounded as FPCR says.";
const ROUNDED: &str = "Rounded to single (FS...) or double (FD...) whatever FPCR says.";

/// FPU arithmetic: mnemonic without rounding prefix, title, two operands,
/// in hardware on every model.
static FPU: &[(&str, &str, bool, bool)] = &[
    ("fabs", "Floating-Point Absolute Value", false, true),
    ("facos", "Arc Cosine", false, false),
    ("fadd", "Floating-Point Add", true, true),
    ("fasin", "Arc Sine", false, false),
    ("fatan", "Arc Tangent", false, false),
    ("fatanh", "Hyperbolic Arc Tangent", false, false),
    ("fcmp", "Floating-Point Compare", true, true),
    ("fcos", "Cosine", false, false),
    ("fcosh", "Hyperbolic Cosine", false, false),
    ("fdiv", "Floating-Point Divide", true, true),
    ("fetox", "e to the x Power", false, false),
    ("fetoxm1", "e to the x Power Minus One", false, false),
    ("fgetexp", "Get Exponent", false, false),
    ("fgetman", "Get Mantissa", false, false),
    ("fint", "Integer Part", false, false),
    ("fintrz", "Integer Part, Round to Zero", false, false),
    ("flog10", "Logarithm to Base 10", false, false),
    ("flog2", "Logarithm to Base 2", false, false),
    ("flogn", "Natural Logarithm", false, false),
    ("flognp1", "Natural Logarithm of x Plus One", false, false),
    ("fmod", "Modulo Remainder", true, false),
    ("fmul", "Floating-Point Multiply", true, true),
    ("fneg", "Floating-Point Negate", false, true),
    ("frem", "IEEE Remainder", true, false),
    ("fscale", "Scale Exponent", true, false),
    ("fsgldiv", "Single-Precision Divide", true, false),
    ("fsglmul", "Single-Precision Multiply", true, false),
    ("fsin", "Sine", false, false),
    ("fsinh", "Hyperbolic Sine", false, false),
    ("fsqrt", "Floating-Point Square Root", false, true),
    ("fsub", "Floating-Point Subtract", true, true),
    ("ftan", "Tangent", false, false),
    ("ftanh", "Hyperbolic Tangent", false, false),
    ("ftentox", "10 to the x Power", false, false),
    ("ftwotox", "2 to the x Power", false, false),
];

/// Families with a condition in the mnemonic: prefix, title, syntax, sizes.
static CONDITIONAL: &[(&str, &str, &[&str], &[&str])] = &[
    (
        "fdb",
        "FDBcc: Test FPU Condition, Decrement and Branch",
        &["FDB<cc> Dn,<label>"],
        &[""],
    ),
    (
        "fs",
        "FScc: Set Byte on FPU Condition",
        &["FS<cc> <ea>"],
        &[".B"],
    ),
    (
        "ftrap",
        "FTRAPcc: Trap on FPU Condition",
        &["FTRAP<cc>", "FTRAP<cc>.W #<data>", "FTRAP<cc>.L #<data>"],
        &["", ".W", ".L"],
    ),
    (
        "pdb",
        "PDBcc: Test MMU Condition, Decrement and Branch",
        &["PDB<cc> Dn,<label>"],
        &[""],
    ),
    (
        "ptrap",
        "PTRAPcc: Trap on MMU Condition",
        &["PTRAP<cc>", "PTRAP<cc>.W #<data>", "PTRAP<cc>.L #<data>"],
        &["", ".W", ".L"],
    ),
    (
        "pb",
        "PBcc: Branch on MMU Condition",
        &["PB<cc>.<size> <label>"],
        &[".W", ".L"],
    ),
    (
        "ps",
        "PScc: Set Byte on MMU Condition",
        &["PS<cc> <ea>"],
        &[".B"],
    ),
];

/// `mnemonic` in lower case.
pub(super) fn lookup(mnemonic: &str) -> Option<OpcodeDoc> {
    let min_cpu = min_cpu_for_mnemonic(&mnemonic.to_ascii_uppercase()).unwrap_or(match mnemonic {
        "pflushn" => MinCpu::Mc68040,
        _ => MinCpu::Mc68000,
    });
    let doc = |mnemonic, title, summary, syntax, valid_sizes, ccr| OpcodeDoc {
        mnemonic,
        title,
        summary,
        syntax,
        valid_sizes,
        min_cpu,
        ccr,
        base_cycles: "see the user's manual",
    };
    if let Some(&(name, title, summary, syntax, sizes, ccr)) =
        ENTRIES.iter().find(|e| e.0 == mnemonic)
    {
        return Some(doc(name, title, summary, syntax, sizes, ccr));
    }
    let arithmetic = |name: &str| FPU.iter().find(|e| e.0 == name);
    if let Some(&(name, title, dyadic, hardware)) = arithmetic(mnemonic) {
        let syntax = if dyadic { DYADIC } else { MONADIC };
        let summary = if hardware {
            HARDWARE
        } else {
            fpu_summary(name)
        };
        return Some(doc(name, title, summary, syntax, FP_SIZES, NONE));
    }
    if m68k_core::opcodes::fpu_short_code(mnemonic).is_some() {
        let base = format!("f{}", &mnemonic[2..]);
        if base == "fmove" {
            let title = "Move and Round Floating-Point Data";
            return Some(doc("fsmove", title, ROUNDED, DYADIC, FP_SIZES, NONE));
        }
        let &(name, title, dyadic, _) = arithmetic(&base)?;
        let syntax = if dyadic { DYADIC } else { MONADIC };
        return Some(doc(name, title, ROUNDED, syntax, FP_SIZES, NONE));
    }
    let &(prefix, title, syntax, sizes) = CONDITIONAL.iter().find(|e| {
        mnemonic.starts_with(e.0)
            && if e.0.starts_with('p') {
                pmmu_conditional(&mnemonic.to_ascii_uppercase()).is_some()
            } else {
                is_fp_condition(mnemonic, e.0)
            }
    })?;
    let summary = if prefix.starts_with('p') {
        "Tests a condition of the 68851's status register. 68020 with a 68851 only."
    } else {
        "Tests the FPU condition codes."
    };
    Some(doc(prefix, title, summary, syntax, sizes, NONE))
}

fn fpu_summary(name: &str) -> &'static str {
    match name {
        // The 68060 has these in hardware again.
        "fint" | "fintrz" | "fsgldiv" | "fsglmul" => {
            "Done by the 68881/68882 and the 68060; the 68040 leaves it to emulation software."
        }
        _ => EMULATED,
    }
}
