//! Regressions for branch sizing and displacement parsing.
//!
//! These came out of building a large multi-file program rather than
//! constructed snippets, so each test states the symptom as it appeared
//! in practice.

use m68k_asm::assembler::Assembler;

const ORIGIN: u32 = 0x8000;

fn assemble(source: &str) -> Result<Vec<u8>, String> {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    asm.assemble_bytes(source).map_err(|e| e.message)
}

/// An assembled image together with its defined symbols.
type Assembled = (Vec<u8>, Vec<(String, u32)>);

/// Assemble and return the symbol table alongside the image — the pair
/// that has to agree, and did not when a branch was silently widened.
fn assemble_with_symbols(source: &str, optimize: bool) -> Result<Assembled, String> {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    asm.set_optimize(optimize);
    let bytes = asm.assemble_bytes(source).map_err(|e| e.message)?;
    let symbols = asm
        .symbols
        .iter()
        .filter(|(_, e)| e.defined)
        .map(|(n, e)| (n.clone(), e.value))
        .collect();
    Ok((bytes, symbols))
}

fn symbol(symbols: &[(String, u32)], name: &str) -> Option<u32> {
    symbols.iter().find(|(n, _)| n == name).map(|(_, v)| *v)
}

// --- Parenthesized expressions in a displacement ---------------------

/// A displacement like `STRIDE*(HEIGHT-8)(A0)` was rejected as
/// unparseable because the parser split at the first `(`, reading an
/// empty displacement.
#[test]
fn displacement_may_be_a_parenthesized_expression() {
    let source = "\
A   EQU 80
B   EQU 256
    ORG $8000
    LEA A*8(A0),A1
    LEA (A*8)(A0),A1
    LEA A*(B-8)(A0),A1
    LEA (A*(B-8))(A0),A1
    MOVE.W #A*(B-8),D0
";
    let bytes = assemble(source).expect("all four LEA forms must assemble");

    // Both spellings of A*8 (=640=$0280) must encode identically, and
    // both spellings of A*(B-8) (=19840=$4D80) likewise. The trailing
    // MOVE.W is the reference value: the same expression outside an
    // addressing mode always parsed correctly.
    assert_eq!(&bytes[0..4], &[0x43, 0xE8, 0x02, 0x80], "A*8(A0)");
    assert_eq!(&bytes[4..8], &[0x43, 0xE8, 0x02, 0x80], "(A*8)(A0)");
    assert_eq!(&bytes[8..12], &[0x43, 0xE8, 0x4D, 0x80], "A*(B-8)(A0)");
    assert_eq!(&bytes[12..16], &[0x43, 0xE8, 0x4D, 0x80], "(A*(B-8))(A0)");
    assert_eq!(&bytes[16..20], &[0x30, 0x3C, 0x4D, 0x80], "#A*(B-8)");
}

/// The ordinary forms must keep working — the fix walks parens backwards
/// and must not mistake an index register's parens for the address part.
#[test]
fn ordinary_displacement_forms_still_parse() {
    let source = "\
OFF EQU 8
    ORG $8000
    MOVE.B  (A0),D1
    MOVE.B  (4,A0),D1
    MOVE.B  OFF(A1),D0
    MOVE.B  (A0,D0.W),D1
    MOVE.B  4(A0,D0.W),D1
    LEA     (A0),A1
";
    assemble(source).expect("standard addressing forms must still parse");
}

// --- Out-of-range `.S` corrupted the symbol table ---------------------

/// The serious one: an explicit `.S` whose target was out of range got
/// silently widened to the word form, but pass 1 had budgeted 2 bytes.
/// Every symbol after it was reported 2 bytes low, so the code was right
/// and the symbol table was wrong — the kind of defect that only shows
/// up once something reads an address out of that table and jumps into
/// the middle of an instruction.
#[test]
fn out_of_range_short_branch_is_rejected_not_silently_widened() {
    for mnemonic in ["BRA", "BSR", "BNE"] {
        let source = format!(
            "\
    ORG $8000
fn: MOVE.L D0,D1
    {mnemonic}.S .far
    DCB.W 200,$4E71
.far:
    NOP
after:
    RTS
"
        );
        let err = assemble(&source)
            .expect_err("an out-of-range .s branch must be an error, not a silent widening");
        assert!(
            err.to_lowercase().contains("out of range"),
            "{mnemonic}.s: error should name the range problem, got: {err}"
        );
    }
}

/// Backwards is the same defect in the other direction.
#[test]
fn out_of_range_backward_short_branch_is_rejected() {
    let source = "\
    ORG $8000
back:
    NOP
    DCB.W 200,$4E71
    BRA.S back
";
    let err = assemble(source).expect_err("backward out-of-range .s must be rejected");
    assert!(err.to_lowercase().contains("out of range"), "got: {err}");
}

/// Without a size suffix the branch relaxes to the word form, and every
/// symbol after it must match the real image layout. This is the case
/// that silently drifted before.
#[test]
fn unsuffixed_branch_keeps_the_symbol_table_aligned_with_the_image() {
    let source = "\
    ORG $8000
fn: MOVE.L D0,D1
    BNE .far
    DCB.W 200,$4E71
.far:
    NOP
after:
    RTS
";
    let (bytes, symbols) = assemble_with_symbols(source, false).expect("must assemble");

    // `after` labels the final RTS, which is the last two bytes.
    let expected = ORIGIN + bytes.len() as u32 - 2;
    assert_eq!(
        symbol(&symbols, "after"),
        Some(expected),
        "symbol table must agree with the {} byte image",
        bytes.len()
    );
}

/// A `.S` branch that does fit must still use the 2-byte form.
#[test]
fn in_range_short_branch_still_encodes_short() {
    let source = "\
    ORG $8000
fn: MOVE.L D0,D1
    BNE.S .near
    NOP
.near:
    NOP
after:
    RTS
";
    let (bytes, symbols) = assemble_with_symbols(source, false).expect("must assemble");
    assert_eq!(bytes.len(), 10, "short branch must stay 2 bytes");
    assert_eq!(symbol(&symbols, "after"), Some(ORIGIN + 8));
}

// --- Zero displacement wasted two bytes -------------------------------

/// `MOVE.L #imm,OFF(A0)` with `OFF EQU 0` emitted the (d16,An) form with
/// a zero displacement word. Under `--optimize` it should use `(An)`.
#[test]
fn zero_displacement_shortens_to_register_indirect_when_optimizing() {
    let source = "\
OFF EQU 0
    ORG $8000
a:  MOVE.L #$12345678,OFF(A0)
b:  MOVE.L #$12345678,(A0)
";
    let (plain, _) = assemble_with_symbols(source, false).expect("must assemble");
    assert_eq!(
        plain.len(),
        14,
        "without --optimize the layout must not move"
    );

    let (optimized, symbols) = assemble_with_symbols(source, true).expect("must assemble");
    assert_eq!(
        optimized.len(),
        12,
        "zero displacement should cost no extra word"
    );
    // Both lines now mean and encode the same thing.
    assert_eq!(&optimized[0..6], &optimized[6..12]);
    assert_eq!(symbol(&symbols, "b"), Some(ORIGIN + 6));
}

/// A non-zero displacement must keep its extension word even when
/// optimizing — the shortcut applies only to a displacement of 0.
#[test]
fn nonzero_displacement_keeps_its_extension_word_when_optimizing() {
    let source = "\
OFF EQU 4
    ORG $8000
    MOVE.L #$12345678,OFF(A0)
";
    let (bytes, _) = assemble_with_symbols(source, true).expect("must assemble");
    assert_eq!(bytes.len(), 8, "displacement 4 still needs its word");
    assert_eq!(&bytes[6..8], &[0x00, 0x04]);
}

// --- Reservation-only source and RS struct offsets --------------------

/// A source file holding nothing but `DS` reservations is a valid BSS
/// file: it asks for a zero-filled image of the reserved size, but was
/// rejected because no instruction existed to take a base address from.
#[test]
fn reservation_only_source_produces_a_zero_filled_image() {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    asm.assemble("    ORG $8000\nv:  DS.L 1\nw:  DS.B 6\n")
        .expect("a pure BSS source must assemble");

    let (bytes, base) =
        m68k_asm::output::generate_binary_from(&asm.code, Some(asm.end_pc()), Some(asm.origin()))
            .expect("reservations must produce an image");

    assert_eq!(base, ORIGIN);
    assert_eq!(bytes.len(), 10, "DS.L 1 + DS.B 6 = 10 bytes");
    assert!(bytes.iter().all(|&b| b == 0), "reserved space is zeroed");
}

/// A file that reserves nothing really is empty, and must stay an error
/// — that guard catches accidentally empty sources.
#[test]
fn truly_empty_source_still_produces_nothing() {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    asm.assemble("    ORG $8000\n").expect("must assemble");

    assert!(
        m68k_asm::output::generate_binary_from(&asm.code, Some(asm.end_pc()), Some(asm.origin()))
            .is_none(),
        "a source with neither code nor reservations has no image"
    );
}

/// `RS` counts bytes from a struct base. `RS.L 1` failed outright with
/// "undefined symbol: l" (the size suffix was evaluated as the count),
/// and the labels resolved to the current PC instead of their offset.
#[test]
fn rs_directives_number_struct_fields_by_byte_offset() {
    let source = "\
        RSRESET
TK_PC   RS.L 1
TK_SR   RS.W 1
TK_NAME RS.B 16
TK_SIZE RS.B 0
        ORG $8000
        MOVE.W #TK_PC,D0
";
    let (_, symbols) = assemble_with_symbols(source, false).expect("RS must assemble");

    assert_eq!(symbol(&symbols, "TK_PC"), Some(0));
    assert_eq!(symbol(&symbols, "TK_SR"), Some(4), "after RS.L 1");
    assert_eq!(symbol(&symbols, "TK_NAME"), Some(6), "after RS.W 1");
    // RS.B 0 reserves nothing: the running total is the struct size.
    assert_eq!(symbol(&symbols, "TK_SIZE"), Some(22), "after RS.B 16");
}

/// The offsets have to survive into an addressing mode, which is what
/// they exist for.
#[test]
fn rs_offsets_work_as_displacements() {
    let source = "\
        RSRESET
F_A     RS.L 1
F_B     RS.W 1
        ORG $8000
        MOVE.L F_A(A0),D0
        MOVE.W F_B(A0),D1
";
    let bytes = assemble(source).expect("RS offsets must address");
    // move.l 0(a0),d0 then move.w 4(a0),d1
    assert_eq!(&bytes[0..4], &[0x20, 0x28, 0x00, 0x00]);
    assert_eq!(&bytes[4..8], &[0x32, 0x28, 0x00, 0x04]);
}

/// `RSSET` starts the counter somewhere other than zero.
#[test]
fn rsset_starts_the_counter_at_a_given_value() {
    let source = "\
        RSSET $10
F1      RS.W 1
F2      RS.L 1
        ORG $8000
        MOVE.W #F1,D0
";
    let (_, symbols) = assemble_with_symbols(source, false).expect("RSSET must assemble");
    assert_eq!(symbol(&symbols, "F1"), Some(0x10));
    assert_eq!(symbol(&symbols, "F2"), Some(0x12));
}

/// An unknown size on RS is a typo, not a word-sized default.
#[test]
fn rs_rejects_an_unknown_size_suffix() {
    let err =
        assemble("        RSRESET\nF   RS.Q 1\n").expect_err("RS.Q is not a size the 68k has");
    assert!(err.to_lowercase().contains("size"), "got: {err}");
}

// --- Absolute-short shortening range ---------------------------------

/// Absolute short is sign-extended, so it reaches `$0000..$7FFF` and the
/// top of the address space — not the unsigned `$0000..$FFFF`. Testing
/// the unsigned range let `$8000..$FFFF` through as short, and the
/// encoder then rejected the operand it had been handed: `--optimize`
/// failed outright on any program based at `$8000`, rather than leaving
/// the long form in place. Shortening is opportunistic.
#[test]
fn optimize_keeps_the_long_form_for_unreachable_addresses() {
    let source = "\
    ORG $8000
    CLR.L v
    LEA v,A0
    MOVE.L v,D0
v:  DC.L 0
";
    let (bytes, _) = assemble_with_symbols(source, true)
        .expect("an address outside short range must keep the long form, not fail");

    // clr.l and move.l in their long-absolute encoding; lea of a label
    // in reach takes the PC-relative form instead.
    assert_eq!(&bytes[0..2], &[0x42, 0xB9], "clr.l must stay long");
    assert_eq!(&bytes[6..8], &[0x41, 0xFA], "lea takes (d16,PC)");
    assert_eq!(&bytes[10..12], &[0x20, 0x39], "move.l must stay long");
}

/// The whole range, in one place: what shortens and what does not.
#[test]
fn optimize_shortens_exactly_the_reachable_addresses() {
    // The mode reaches the bottom and the top of memory. The top half
    // has three spellings for the same location -- 24-bit ($FFFFF0, how
    // Amiga sources write it), 32-bit ($FFFFFFF0) and negative -- and
    // all of them must shorten.
    const SHORT: [u32; 7] = [
        0x0000_1000,
        0x0000_7FFF,
        0x00FF_8000,
        0x00FF_FFF0,
        0x00FF_FFFF,
        0xFFFF_8000,
        0xFFFF_FFF0,
    ];
    // $FF7FFF is one below the top half and genuinely unreachable --
    // the off-by-one guard on that boundary. $DFF180 is the Amiga
    // custom-chip base, which really does need the long form.
    const LONG: [u32; 5] = [
        0x0000_8000,
        0x0000_FFFF,
        0x0001_0000,
        0x00FF_7FFF,
        0x00DF_F180,
    ];

    for addr in SHORT {
        let source = format!("    ORG $1000\n    CLR.L ${addr:08X}\n");
        let (bytes, _) = assemble_with_symbols(&source, true)
            .unwrap_or_else(|e| panic!("${addr:08X} must assemble: {e}"));
        assert_eq!(
            &bytes[0..2],
            &[0x42, 0xB8],
            "${addr:08X} is reachable and should shorten"
        );
    }

    for addr in LONG {
        let source = format!("    ORG $1000\n    CLR.L ${addr:08X}\n");
        let (bytes, _) = assemble_with_symbols(&source, true)
            .unwrap_or_else(|e| panic!("${addr:08X} must assemble: {e}"));
        assert_eq!(
            &bytes[0..2],
            &[0x42, 0xB9],
            "${addr:08X} is not reachable and must stay long"
        );
    }
}

/// The high half must survive the round trip: `$FFFF8000` and `-32768`
/// name the same location and encode to the same extension word.
#[test]
fn high_addresses_shorten_to_a_sign_extended_word() {
    let (bytes, _) =
        assemble_with_symbols("    ORG $1000\n    CLR.L $FFFF8000\n", true).expect("must assemble");
    assert_eq!(&bytes[0..4], &[0x42, 0xB8, 0x80, 0x00]);

    let (top, _) =
        assemble_with_symbols("    ORG $1000\n    CLR.L $FFFFFFFF\n", true).expect("must assemble");
    assert_eq!(&top[0..4], &[0x42, 0xB8, 0xFF, 0xFF]);
}

/// Without `--optimize` nothing shortens, whatever the address.
#[test]
fn addresses_stay_long_without_optimize() {
    let (bytes, _) =
        assemble_with_symbols("    ORG $1000\n    CLR.L $1000\n", false).expect("must assemble");
    assert_eq!(
        &bytes[0..2],
        &[0x42, 0xB9],
        "no shortening without the flag"
    );
}

/// The top of memory can be written 24-bit, 32-bit or negative, and all
/// three name one location — so all three must produce the same short
/// encoding. Only the 32-bit spelling shortened before, which made
/// `$FFFFF0` silently cost two bytes more than `$FFFFFFF0`.
#[test]
fn every_spelling_of_a_high_address_encodes_the_same() {
    let mut seen = Vec::new();
    for spelling in ["$FFFFF0", "$FFFFFFF0", "-16"] {
        let source = format!("    ORG $1000\n    CLR.L {spelling}\n");
        let (bytes, _) = assemble_with_symbols(&source, true)
            .unwrap_or_else(|e| panic!("{spelling} must assemble: {e}"));
        seen.push(bytes[0..4].to_vec());
    }
    assert_eq!(seen[0], vec![0x42, 0xB8, 0xFF, 0xF0], "24-bit spelling");
    assert_eq!(seen[0], seen[1], "24-bit and 32-bit must agree");
    assert_eq!(seen[0], seen[2], "24-bit and negative must agree");
}

/// A shortened high address has to survive the round trip through the
/// disassembler, or the saving costs correctness.
#[test]
fn a_shortened_high_address_round_trips() {
    let (bytes, _) =
        assemble_with_symbols("    ORG $1000\n    CLR.L $FFFFF0\n", true).expect("must assemble");

    let mut dis = m68k_disasm::disassembler::Disassembler::new(bytes, 0x1000);
    dis.set_cpu("68000");
    let lines = dis.disassemble();
    let text = lines[0].text.to_lowercase();

    // Printed sign-extended to 32 bits, with the .w suffix that makes it
    // reassemble to the same four bytes.
    assert!(text.contains("$fffffff0.w"), "got: {text}");
}

// --- Silent truncation and misleading locations ----------------------

/// A bare identifier that never gets defined is a typo. It used to
/// assemble to address 0 with exit status 0 — `JSR tippfehler` became
/// `jsr $0.w`, working output for a program that cannot run.
#[test]
fn undefined_symbols_are_rejected_rather_than_assembled_as_zero() {
    for source in [
        "    ORG $1000\n    JSR nothere\n",
        "    ORG $1000\n    MOVE.L nothere,D0\n",
    ] {
        let err = assemble(source).expect_err("an undefined symbol must fail the build");
        assert!(
            err.contains("undefined symbol") && err.contains("nothere"),
            "error should name the missing symbol, got: {err}"
        );
    }
}

/// A forward reference is not an undefined symbol — the check must not
/// catch the ordinary case of using a label before defining it.
#[test]
fn forward_references_still_assemble() {
    assemble("    ORG $1000\n    BRA later\n    NOP\nlater:\n    RTS\n")
        .expect("a forward reference is legitimate");
}

/// The brief-format index displacement is 8 bits. Masking an oversized
/// value into it silently addressed a different location: `316(A0,D2.L)`
/// read 316 bytes away from where the source said.
#[test]
fn oversized_index_displacement_is_rejected() {
    for disp in ["316", "-200", "128", "-129"] {
        let source = format!("    ORG $1000\n    MOVE.L {disp}(A0,D2.L),D0\n");
        assert!(
            assemble(&source).is_err(),
            "{disp} does not fit 8 bits and must be rejected"
        );
    }
}

/// The values that do fit must keep working, including the boundaries.
#[test]
fn index_displacement_boundaries_still_assemble() {
    for disp in ["127", "-128", "0"] {
        let source = format!("    ORG $1000\n    MOVE.L {disp}(A0,D2.L),D0\n");
        assemble(&source).unwrap_or_else(|e| panic!("{disp} fits 8 bits: {e}"));
    }
}

/// ANDI/ORI/EORI/CMPI/ADDI/SUBI each masked their immediate into place
/// without a range check, so `ANDI.B #300,D0` assembled to `#$2C` and
/// reported success. `MOVE.B #300` already rejected the same value.
#[test]
fn oversized_immediates_are_rejected_in_the_immediate_family() {
    for mnemonic in ["ANDI", "ORI", "EORI", "CMPI", "ADDI", "SUBI"] {
        let source = format!("    ORG $1000\n    {mnemonic}.B #300,D0\n");
        let err = assemble(&source).expect_err(&format!("{mnemonic}.B #300 does not fit a byte"));
        assert!(
            err.contains("out of range"),
            "{mnemonic}: error should name the range, got: {err}"
        );
    }
    assemble("    ORG $1000\n    ANDI.W #$10000,D0\n")
        .expect_err("a word immediate above $FFFF must be rejected");
}

/// Both spellings of a byte's bit pattern stay valid — `#$FF` and `#-1`
/// mean one thing here, and rejecting either would break real sources.
#[test]
fn immediate_family_accepts_both_signs_of_the_same_pattern() {
    for source in [
        "    ORG $1000\n    ANDI.B #$FF,D0\n",
        "    ORG $1000\n    ANDI.B #-1,D0\n",
        "    ORG $1000\n    CMPI.W #$FFFF,D0\n",
        "    ORG $1000\n    CMPI.W #-32768,D0\n",
    ] {
        assemble(source).unwrap_or_else(|e| panic!("{source:?} is a valid immediate: {e}"));
    }
}

/// A macro named like a directive can never be invoked: the expansion
/// check skips anything that parses as a directive, so the definition
/// was stored and then silently ignored at every call site.
#[test]
fn a_macro_named_like_a_directive_is_rejected() {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    let _ = asm.assemble("DATA MACRO\n    DC.W $1234\n    ENDM\n    ORG $1000\n    DATA\n");
    let reported: String = asm
        .errors
        .errors
        .iter()
        .map(|d| d.message.to_lowercase())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        reported.contains("clash") || reported.contains("directive"),
        "the name conflict must be reported, got: {reported:?}"
    );
}

/// A macro with a name of its own still works.
#[test]
fn a_macro_with_a_free_name_still_expands() {
    let bytes = assemble("MYMAC MACRO\n    NOP\n    ENDM\n    ORG $1000\n    MYMAC\n")
        .expect("an ordinary macro must expand");
    assert_eq!(bytes, vec![0x4E, 0x71], "the body should be one NOP");
}

/// A missing include must name the file that asked for it and the line
/// within *that* file. The error is raised while expansion is still
/// running, so there is no source map yet — translating it as if there
/// were one reported the outer file's line instead.
#[test]
fn a_missing_include_names_its_own_file_and_line() {
    let dir = std::env::temp_dir().join("m68k_missing_include_test");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.s"), "; 1\n; 2\n    INCLUDE \"absent.i\"\n").unwrap();

    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    asm.set_source_root(dir.clone());
    let err = asm
        .assemble("    ORG $1000\n    NOP\n    INCLUDE \"a.s\"\n    NOP\n")
        .expect_err("the include is missing");

    assert_eq!(
        err.file.as_deref(),
        Some("a.s"),
        "the file that asked for it, not the top-level source"
    );
    assert_eq!(err.line_no, Some(3), "line 3 of a.s is the INCLUDE");

    let _ = std::fs::remove_dir_all(&dir);
}

/// At the top level there is no enclosing file, so the location stays
/// relative to the source being assembled.
#[test]
fn a_missing_include_at_the_top_level_has_no_file_of_its_own() {
    let mut asm = Assembler::new(ORIGIN);
    asm.set_cpu("68000");
    let err = asm
        .assemble("    ORG $1000\n    NOP\n    NOP\n    INCLUDE \"absent.i\"\n")
        .expect_err("the include is missing");

    assert_eq!(err.file, None, "top level: the caller knows the name");
    assert_eq!(err.line_no, Some(4));
}

/// `--optimize` relaxes a jump to a label into a branch and an LEA/PEA of
/// a label into the PC-relative form; the symbol table follows the
/// shrunk layout. An EQU is not a label and keeps the absolute form, as
/// does a target out of 16-bit reach.
#[test]
fn jumps_and_lea_to_labels_relax_to_pc_relative_when_optimizing() {
    let source = "\
HW      equ     $dff000
start:  jsr     near
        jmp     near
        lea     near,a0
        pea     near
        jsr     HW
        lea     HW,a1
        jsr     far
        lea     far,a2
        jsr     (a0)
near:   rts
        dcb.b   40000,0
far:    rts
end:
";
    let (plain, symbols) = assemble_with_symbols(source, false).expect("must assemble");
    assert_eq!(
        &plain[0..2],
        &[0x4E, 0xB9],
        "JSR stays absolute without --optimize"
    );
    let base = symbol(&symbols, "start").expect("start");
    assert_eq!(symbol(&symbols, "near"), Some(base + 6 * 8 + 2));

    let (bytes, symbols) = assemble_with_symbols(source, true).expect("must assemble");
    // near is 2 + 2 + 4 + 4 + 6 + 6 + 6 + 6 + 2 bytes past start
    let near = (symbol(&symbols, "near").expect("near") - base) as usize;
    assert_eq!(near, 38, "{symbols:?}");
    let w = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
    assert_eq!(
        w(0),
        0x6100 | ((near - 2) as u16 & 0xFF),
        "jsr near -> BSR.S"
    );
    assert_eq!(
        w(2),
        0x6000 | ((near - 4) as u16 & 0xFF),
        "jmp near -> BRA.S"
    );
    assert_eq!(
        [w(4), w(6)],
        [0x41FA, (near - 6) as u16],
        "lea near,a0 -> (d16,PC)"
    );
    assert_eq!(
        [w(8), w(10)],
        [0x487A, (near - 10) as u16],
        "pea near -> (d16,PC)"
    );
    assert_eq!(
        [w(12), w(14), w(16)],
        [0x4EB9, 0x00DF, 0xF000],
        "jsr EQU stays absolute"
    );
    assert_eq!(w(18), 0x43F9, "lea EQU,a1 stays absolute");
    assert_eq!(w(24), 0x4EB9, "jsr far stays absolute");
    assert_eq!(w(30), 0x45F9, "lea far,a2 stays absolute");
    assert_eq!(w(36), 0x4E90, "jsr (a0) is untouched");
    assert_eq!(
        symbol(&symbols, "end"),
        Some(base + bytes.len() as u32),
        "symbols follow the image"
    );
}

/// A program with more than one section keeps every absolute form: the
/// distance between sections is not fixed. Both sections of this image
/// share an origin, so only the symbols say what was encoded.
#[test]
fn two_sections_keep_absolute_jumps_when_optimizing() {
    let source = "\
        section text
start:  jsr     sub
        lea     sub,a0
sub:    rts
        section data
tab:    dc.w    1
";
    let (_, symbols) = assemble_with_symbols(source, true).expect("must assemble");
    let at = |name: &str| symbol(&symbols, name).expect(name);
    assert_eq!(at("sub") - at("start"), 6 + 6, "{symbols:?}");
}

/// A branch to the instruction right after it has displacement 2 in the
/// word form and 0 once shortened, which the short form cannot encode:
/// `--optimize` must keep the word form rather than fail.
#[test]
fn branch_to_the_next_instruction_keeps_the_word_form_when_optimizing() {
    let source = "start:  bra     next\nnext:   nop\n        jsr     next\n";
    let (bytes, _) = assemble_with_symbols(source, true).expect("must assemble");
    assert_eq!(&bytes[0..4], &[0x60, 0x00, 0x00, 0x02], "{bytes:02X?}");
    // The JSR backwards is short: the target does not move with it.
    assert_eq!(&bytes[6..8], &[0x61, 0xFC], "{bytes:02X?}");
}

/// During relaxation a label further down still holds the previous
/// round's address. Once the layout moved by more than a brief index
/// displacement can span, the trial encoding of `.tab(PC,D0.W)` failed
/// and its size estimate fell to a placeholder, which pass 2 then
/// exceeded: every label after it was off. The layout has to settle
/// before pass 2 runs.
#[test]
fn layout_settles_when_estimates_depend_on_moved_labels() {
    let mut source = String::from("start:\n");
    for _ in 0..80 {
        source.push_str("        jsr     sub\n");
    }
    source.push_str(
        "f:      move.b  .tab(pc,d0.w),(a1)+\n        rts\n.tab:   dc.b    0,1,2,3\nsub:    rts\nend:\n",
    );
    let (bytes, symbols) = assemble_with_symbols(&source, true).expect("must assemble");
    let at = |name: &str| symbol(&symbols, name).expect(name);
    let start = at("start");
    assert_eq!(
        at("end"),
        start + bytes.len() as u32,
        "symbols follow the image: {symbols:?}"
    );
    // move.b (d8,PC,D0.W): opword, then the brief extension with d8 = 4
    // (the rts between the move and the table).
    let f = (at("f") - start) as usize;
    assert_eq!(&bytes[f..f + 4], &[0x12, 0xFB, 0x00, 0x04], "{bytes:02X?}");
}

/// A forward reference with a size suffix (`JMP later.L`) fell through
/// to "cannot parse operand" in pass 1, which the size estimate took as
/// 2 bytes; a conditional over a span containing it then saw one value
/// in pass 1 and another in pass 2.
#[test]
fn suffixed_forward_reference_has_its_size_in_pass_1() {
    let source = "\
t:      dc.l    0
        jmp     a.l
t_end:
        ifne    t_end-t-10
        fail    \"span\"
        endc
a:      rts
";
    let bytes = assemble(source).expect("the span is 10 bytes in both passes");
    assert_eq!(
        &bytes[4..10],
        &[0x4E, 0xF9, 0x00, 0x00, 0x80, 0x0A],
        "{bytes:02X?}"
    );
    let err = assemble("        jmp     nothere.l\n").expect_err("must still fail");
    assert!(
        err.contains("undefined symbol") && err.contains("nothere"),
        "{err}"
    );
}

/// The absolute modes in Motorola's own notation, `(xxx).W`/`(xxx).L`.
#[test]
fn parenthesised_absolute_with_size_suffix() {
    let bytes = assemble("        jmp     (a).l\n        jmp     ($1000).w\na:      rts\n")
        .expect("must assemble");
    assert_eq!(
        &bytes[0..6],
        &[0x4E, 0xF9, 0x00, 0x00, 0x80, 0x0A],
        "{bytes:02X?}"
    );
    assert_eq!(&bytes[6..10], &[0x4E, 0xF8, 0x10, 0x00], "{bytes:02X?}");
}

/// A run of `JMP`s is a jump table whose entries are reached by a fixed
/// stride; shortening one to `BRA.W` under `--optimize` moved every entry
/// after it.
#[test]
fn consecutive_jumps_keep_their_stride_when_optimizing() {
    let source = "\
tab:    jmp     a
        jmp     b
        jmp     c
        jsr     a
a:      rts
b:      rts
c:      rts
";
    let (bytes, symbols) = assemble_with_symbols(source, true).expect("must assemble");
    let at = |name: &str| symbol(&symbols, name).expect(name);
    assert_eq!(at("a") - at("tab"), 3 * 6 + 4, "{symbols:?}");
    assert_eq!(
        bytes[18], 0x61,
        "the JSR after the table still relaxes: {bytes:02X?}"
    );
}

/// `REPT` closed only at `ENDR`; with `ENDM` it swallowed the rest of the
/// file and repeated it, which doubled every label after the block.
#[test]
fn rept_closes_at_endm_as_well_as_endr() {
    for end in ["endr", "endm"] {
        let source = format!(
            "        rept    2\n        nop\n        {end}\n        rts\nlate    equ     1\n"
        );
        let bytes = assemble(&source).expect(end);
        assert_eq!(
            bytes,
            [0x4E, 0x71, 0x4E, 0x71, 0x4E, 0x75],
            "{end}: {bytes:02X?}"
        );
    }
}

/// `LEA` starts at its absolute size and shrinks while the branches grow, so
/// a branch over many of them was judged by a distance that no longer holds.
#[test]
fn branches_over_code_that_shrinks_become_short() {
    let source = format!(" bra end\nv:{}end: rts\n", " lea v,a0\n".repeat(25));
    let (bytes, _) = assemble_with_symbols(&source, true).unwrap();
    assert_eq!(bytes[..2], [0x60, 100]);
    assert_eq!(bytes.len(), 2 + 25 * 4 + 2);
}

/// Each branch reaches just far enough until the next one grows.
#[test]
fn long_chains_of_growing_branches_settle() {
    let mut source = String::new();
    for i in 0..300 {
        source += &format!("l{i}: bra l{}\n ds.b 122\n", i + 2);
    }
    source += "l300: nop\n ds.b 126\nl301: rts\n";
    let (bytes, _) = assemble_with_symbols(&source, true).unwrap();
    assert!(bytes.len() > 300 * 124);
}
