//! Source an encoding cannot hold is an error, never a different
//! instruction, and the forms next to it still assemble.

use m68k_asm::assembler::Assembler;

fn assemble(cpu: &str, line: &str) -> Result<Vec<u16>, String> {
    let mut asm = Assembler::new(0);
    asm.set_cpu(cpu);
    let bytes = asm
        .assemble_bytes(&format!(" {line}\n"))
        .map_err(|e| e.message)?;
    Ok(bytes
        .chunks(2)
        .map(|w| u16::from_be_bytes([w[0], w[1]]))
        .collect())
}

#[test]
fn surplus_operands_and_out_of_range_fields() {
    for line in [
        "add.l d0,d1,d2",
        "clr.l d0,d1",
        "jmp (a0),d0",
        "lea (a0),a1,a2",
        "bra 4,6",
        "lsl.w #3,(a0)",
        "lsl.w d1,(a0)",
        "lsl.w #264,d0",
        "addq.w #257,d0",
        "subq.l #264,a0",
        "adda.w #$12345,a0",
        "suba.w #$12345,a0",
        "addi.l #$123456789,d0",
        "cmpi.l #$123456789,d0",
        "link.w a0,#$12345",
        "movep.w $8000(a0),d0",
        "movem.l #$12345,-(a0)",
        "cmp.b d0,a1",
        "add.b #1,a1",
        "sub.b d3,a1",
        "move.w 4(a0,d0.w,d1.w),d0",
        "move.w (a0,d0.b),d0",
    ] {
        assert!(assemble("68000", line).is_err(), "{line}");
    }
    for line in [
        "trapeq.w #$12345",
        "trapeq.l #$123456789",
        "ftrapeq.w #$12345",
        "ptrapbs.w #$12345",
        "callm #256,(a0)",
        "link.l a0,#$123456789",
        "fmovecr #128,fp0",
        "fmovem.x fp2-fp0,-(a0)",
        "fmovem.l fp0-fp3,-(a0)",
        "fmovem.x fpcr,-(a0)",
        "fsincos.d d0,fp1:fp2",
        "moves.b d0,d1",
        "move.w ([a0,d0.w],d1.w,4),d0",
        "move.w ([a0],4,4),d0",
        "move.w ([4,4,a0]),d0",
        "move.w ([a0,d0.s]),d0",
    ] {
        assert!(assemble("68020", line).is_err(), "{line}");
    }
    for line in ["cinva #4", "cpushl #7,(a0)", "fsmove.x d0,fp1"] {
        assert!(assemble("68040", line).is_err(), "{line}");
    }
    assert!(assemble("68060", "lpstop #$12345").is_err());
}

#[test]
fn forms_next_to_the_rejected_ones() {
    let cases: &[(&str, &str, &[u16])] = &[
        ("68000", "lsl.w #1,(a0)", &[0xE3D0]),
        ("68000", "lsl.w (a0)", &[0xE3D0]),
        ("68000", "lsl.w #8,d0", &[0xE148]),
        ("68000", "addq.w #8,d0", &[0x5040]),
        ("68000", "adda.w #$FFFF,a0", &[0xD0FC, 0xFFFF]),
        ("68000", "cmp.w d0,a1", &[0xB2C0]),
        ("68000", "movep.w -4(a0),d0", &[0x0108, 0xFFFC]),
        ("68000", "link a5,#-8", &[0x4E55, 0xFFF8]),
        ("68020", "move.w ([4,a0,a2]),d0", &[0x3030, 0xA121, 4]),
        ("68020", "fmovecr.x #11,fp3", &[0xF200, 0x5D8B]),
        ("68040", "fsabs.x fp4", &[0xF200, 0x1258]),
        ("68020", "fmovem.l fpcr,-(a0)", &[0xF220, 0xB000]),
    ];
    for (cpu, line, words) in cases {
        assert_eq!(assemble(cpu, line).as_deref(), Ok(*words), "{line}");
    }
}

#[test]
fn packed_constants_round() {
    let words = |line: &str| assemble("68020", line).unwrap();
    // 18 digits: the last one rounds, a tie to even.
    assert_eq!(
        words("dc.p 1.23456789012345678")[2..],
        [0x2345, 0x6789, 0x0123, 0x4568]
    );
    assert_eq!(words("dc.p 9.99999999999999999")[..3], [1, 1, 0]);
}

#[test]
fn register_lists_and_control_registers_belong_to_their_instructions() {
    for line in [
        "move.l d2-d3,-(sp)",
        "add.l d2/d3,d0",
        "move.l vbr,d0",
        "moveq d0-d1,d2",
        "movem.l fp0-fp3,-(sp)",
        "movem.l vbr,-(sp)",
        "fmovem.x d0-d3,-(sp)",
        "bra #4",
        "dbra d0,#4",
        "bfextu d0{1:2}",
        "bftst d0{1:2},d1",
        "trapeq.w 5",
        "trapeq.w",
    ] {
        assert!(assemble("68020", line).is_err(), "{line}");
    }
    assert_eq!(
        assemble("68020", "movem.l d2-d3,-(sp)").unwrap(),
        [0x48E7, 0x3000]
    );
    assert_eq!(assemble("68020", "movec vbr,d0").unwrap(), [0x4E7A, 0x0801]);
    let message = assemble("68000", "addq.w #0,d0").unwrap_err();
    assert!(message.contains("1..8"), "{message}");
}

#[test]
fn small_negative_numbers_in_every_spelling() {
    for (line, words) in [
        ("move.w #$FFFFFFFE,d0", vec![0x303C, 0xFFFE]),
        ("and.b #$FFFFFFF0,d0", vec![0xC03C, 0x00F0]),
        ("link a0,#$FFFFFFFC", vec![0x4E50, 0xFFFC]),
        ("adda.w #$FFFFFFFE,a0", vec![0xD0FC, 0xFFFE]),
        ("moveq #$FFFFFFFF,d0", vec![0x70FF]),
    ] {
        assert_eq!(assemble("68000", line).unwrap(), words, "{line}");
    }
    assert!(assemble("68000", "move.w #$FFFF0000,d0").is_err());
}

#[test]
fn constants_are_32_bits_wide() {
    let source = "nop\nh set 5381\n rept 20\nh set h*33+7\n endr\n dc.w h&$FFFF\n";
    assert_eq!(
        assemble("68000", source.trim_start()).unwrap(),
        [0x4E71, 0x5051]
    );
    let source = "rsset -8\nx rs.w 1\n link a5,#x\n move.w x(a5),d0";
    let words = assemble("68000", source).unwrap();
    assert_eq!(words, [0x4E55, 0xFFF8, 0x302D, 0xFFF8]);
}

#[test]
fn register_names_as_text_and_with_sizes() {
    let source = "nop\nA equr d5\ncnt equr d2\nsp.top equ 12\n move.w #'A',d0\n \
                  move.w (a0,cnt.w),d0\n move.w (sp.top,a0),d1";
    assert_eq!(
        assemble("68000", source).unwrap(),
        [0x4E71, 0x303C, 0x0041, 0x3030, 0x2000, 0x3228, 0x000C]
    );
}

/// A size an instruction does not have was ignored.
#[test]
fn sizes_an_instruction_lacks() {
    for line in [
        "jmp.q (a0)",
        "nop.x",
        "abcd.w d0,d1",
        "move.b #0,ccr",
        "move.l sr,d0",
        "move.w usp,a0",
        "andi.w #0,ccr",
        "andi.b #0,sr",
        "movec.w vbr,d0",
        "divsl.w d0,d1:d2",
        "fmove.l fp0,fp1",
        "fmove.q (a0),fp1",
        "fmove.x fpcr,-(a7)",
        "fbeq.b 4",
        "fseq.w (a0)",
        "ftst.d fp0",
        "pmove.l crp,(a0)",
        "pmove.w tc,(a0)",
    ] {
        assert!(assemble("68030", line).is_err(), "{line}");
    }
    for line in [
        "jmp.l (a0)",
        "abcd.b d0,d1",
        "move.w #0,ccr",
        "move.l usp,a0",
        "andi.b #0,ccr",
        "fmove.x fp0,fp1",
        "fmove.l fpcr,-(a7)",
        "fmove.p fp0,(a0){#3}",
        "fbeq.w 4",
        "pmove.d crp,(a0)",
        "pmove.w mmusr,(a0)",
    ] {
        assert!(assemble("68030", line).is_ok(), "{line}");
    }
}

#[test]
fn doubled_quotes_and_symbolic_k_factors() {
    let words = |line| assemble("68020", line).unwrap();
    assert_eq!(words("moveq #'''',d0"), [0x7027]);
    assert_eq!(words("moveq #\"\"\"\",d0"), [0x7022]);
    assert_eq!(words("move.l #'''a''',d0"), [0x203C, 0x0027, 0x6127]);
    assert_eq!(words("fmove.p fp0,(a0){#K-1}\nK equ 7"), [0xF210, 0x6C06]);
    assert!(assemble("68020", "fmove.p fp0,(a0){#K}\nK equ 64").is_err());
}

/// An alias is found in any case unless a symbol has just that spelling.
#[test]
fn register_aliases_yield_to_symbols() {
    let words = |line| assemble("68000", line).unwrap();
    assert_eq!(words("nop\nCNT equr d3\n moveq #1,cnt"), [0x4E71, 0x7601]);
    assert_eq!(
        words("nop\nA equr d3\n moveq #a,A\n moveq #a,d1\na equ 5"),
        [0x4E71, 0x7605, 0x7205]
    );
}

#[test]
fn complements_are_32_bits_wide() {
    for (line, words) in [
        ("and.l #~$C0007FFF,d0", vec![0xC0BC, 0x3FFF, 0x8000]),
        ("andi.l #~$C0007FFF,d0", vec![0x0280, 0x3FFF, 0x8000]),
        ("move.l #!$80000000,d0", vec![0x203C, 0x7FFF, 0xFFFF]),
        ("dc.l ~$C0007FFF", vec![0x3FFF, 0x8000]),
        ("dc.l ~($C0000000|$7FFF)", vec![0x3FFF, 0x8000]),
        ("dc.l ~~$C0007FFF", vec![0xC000, 0x7FFF]),
        ("dc.l ~0,~$7FFFFFFF", vec![0xFFFF, 0xFFFF, 0x8000, 0x0000]),
        ("moveq #~$FFFFFFFE,d0", vec![0x7001]),
        ("and.w #~5,d0", vec![0xC07C, 0xFFFA]),
        ("and.b #~5,d0", vec![0xC03C, 0x00FA]),
    ] {
        assert_eq!(assemble("68000", line).as_ref(), Ok(&words), "{line}");
    }
    // The complement is that of a longword, so these do not fit.
    for line in ["and.w #~$8000,d0", "dc.b ~$80", "dc.l ~$100000000"] {
        assert!(assemble("68000", line).is_err(), "{line}");
    }
}
