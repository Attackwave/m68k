//! `--fpu`, `FPU <n>` and `.fpu`: the 68881/68882 instruction set on a
//! 68000/68010, with everything else still that of the CPU.

use m68k_asm::assembler::Assembler;
use m68k_asm::gas::{self, SourceFile};

fn asm(cpu: &str, fpu: bool, source: &str) -> Result<Vec<u8>, String> {
    let mut asm = Assembler::new(0);
    asm.set_cpu(cpu);
    asm.set_fpu(fpu);
    let code = asm.assemble(source).map_err(|e| e.message)?;
    let bytes = code
        .iter()
        .flat_map(|i| i.words.iter().flat_map(|w| w.to_be_bytes()))
        .collect();
    let errors: Vec<String> = asm.diagnostics().into_iter().map(|d| d.message).collect();
    if errors.is_empty() {
        Ok(bytes)
    } else {
        Err(errors.join("\n"))
    }
}

fn gas(cpu: &str, fpu: bool, sources: &[&str]) -> Result<Vec<u8>, String> {
    let files: Vec<SourceFile> = sources
        .iter()
        .enumerate()
        .map(|(i, text)| SourceFile {
            name: format!("{i}.s"),
            text: text.to_string(),
        })
        .collect();
    gas::assemble(&files, cpu, fpu, 0)
        .map(|image| image.image)
        .map_err(|e| {
            e.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        })
}

/// Every 68881 instruction group over the addressing modes of a 68000.
fn instructions() -> Vec<String> {
    let control = [
        "(a0)",
        "16(a0)",
        "8(a0,d1.w)",
        "-8(a0,a1.l)",
        "$1234.w",
        "$123456",
    ];
    let pc = ["here(pc)", "here(pc,d1.w)"];
    let mut out: Vec<String> = [
        "fmove.x fp1,fp2",
        "fmove.l d0,fp1",
        "fmove.s fp1,d0",
        "fmove.l #5,fp0",
        "fmove.d #1.5,fp0",
        "fmove.x #1.5,fp0",
        "fmovecr #$f,fp3",
        "fsqrt fp2",
        "fsincos.x fp0,fp1:fp2",
        "ftst fp3",
        "fadd.w d3,fp1",
        "fmove.l fpcr,d0",
        "fmove.l d0,fpsr",
        "fmove.l fpiar,a0",
        "fmove.p fp1,(a0){#4}",
        "fmove.p fp1,-(a7){d2}",
        "fmovem.x d1,-(a7)",
        "fmovem.x (a7)+,d1",
        "fbeq here",
        "fbne.l here",
        "fdbeq d0,here",
        "fseq d0",
        "ftrapeq",
        "ftrapne.w #1",
        "ftrapne.l #1",
        "fnop",
        "fsave -(a7)",
        "frestore (a7)+",
    ]
    .map(String::from)
    .to_vec();
    for ea in control.iter().chain(&["(a0)+", "-(a0)"]) {
        for op in ["fmove", "fadd", "fcmp"] {
            for size in ["b", "w", "l", "s", "d", "x", "p"] {
                out.push(format!("{op}.{size} {ea},fp1"));
            }
        }
        out.push(format!("fmove.x fp1,{ea}"));
        out.push(format!("fseq {ea}"));
    }
    for ea in control {
        out.push(format!("fmovem.x fp0-fp3,{ea}"));
        out.push(format!("fmovem.l fpcr/fpsr,{ea}"));
        out.push(format!("fsave {ea}"));
        out.push(format!("frestore {ea}"));
    }
    for ea in pc {
        out.push(format!("fmove.d {ea},fp1"));
        out.push(format!("fmovem.x {ea},fp0-fp3"));
        out.push(format!("frestore {ea}"));
    }
    out
}

#[test]
fn encodings_equal_those_of_a_68020() {
    for insn in instructions() {
        let source = format!("here:\n {insn}\n");
        let expected = asm("68020", false, &source).unwrap_or_else(|e| panic!("{insn}: {e}"));
        assert!(expected.len() >= 2, "{insn}");
        for cpu in ["68000", "68010"] {
            assert_eq!(asm(cpu, true, &source).as_ref(), Ok(&expected), "{insn}");
            let e = asm(cpu, false, &source).unwrap_err();
            assert!(e.contains("--fpu"), "{insn}: {e}");
        }
    }
}

#[test]
fn everything_else_stays_a_68000() {
    for insn in [
        "mulu.l d0,d1",
        "bfins d0,d1{1:2}",
        "bra.l here",
        "fmove.x (a0,d0.l*4),fp0",
        "fmove.x ([a0],4),fp0",
        "fmove.x $12345(a0),fp0",
        "fmove.x (a0,d0.l*4){#1},fp0",
        "fmove.p fp0,(a0,d0.l*4){#1}",
        "fsmove.x fp0,fp1",
        "fdadd.x fp0,fp1",
        "ptestr #1,(a0),#1",
    ] {
        let source = format!("here:\n {insn}\n");
        assert!(asm("68000", true, &source).is_err(), "{insn}");
    }
}

#[test]
fn fpu_directive_leaves_the_cpu_alone() {
    assert_eq!(
        asm("68000", false, " fpu 1\n fnop\n").unwrap(),
        [0xF2, 0x80, 0, 0]
    );
    assert!(asm("68000", false, " fpu 1\n mulu.l d0,d1\n").is_err());
    // Off again, also after `--fpu`; the setting outlives `MACHINE`.
    assert!(asm("68000", false, " fpu 1\n fnop\n fpu 0\n fnop\n").is_err());
    assert!(asm("68000", true, " fpu 0\n fnop\n").is_err());
    assert!(asm("68000", true, " fnop\n fpu 0\n").is_ok());
    assert!(asm("68020", false, " fpu 1\n machine 68000\n fnop\n").is_ok());
    // From the 68020 on the FPU is there either way.
    assert!(asm("68020", false, " fpu 0\n fnop\n mulu.l d0,d1\n").is_ok());
}

#[test]
fn gas_branches_reach_as_on_a_68000() {
    let source = "\t.text\n\tfmove.x %fp0,%fp1\n\tjra far\n\tjbsr far\n\tfjeq far\n\t.space 40000\nfar:\trts\n";
    let far = 4 + 6 + 6 + 6 + 40000u32;
    let image = gas("68000", true, &[source]).unwrap();
    let mut expected = vec![0xF2, 0, 0, 0x80, 0x4E, 0xF9];
    expected.extend(far.to_be_bytes());
    expected.extend([0x4E, 0xB9]);
    expected.extend(far.to_be_bytes());
    expected.extend([0xF2, 0xC1]);
    expected.extend((far - 18).to_be_bytes());
    assert_eq!(image[..22], expected);
    assert_eq!(gas("68020", false, &[source]).unwrap()[4..6], [0x60, 0xFF]);

    for insn in [
        "mulu.l %d0,%d1",
        "bra.l x",
        "fmove.x (%a0,%d0.l*4),%fp0",
        "fsmove.x %fp0,%fp1",
    ] {
        let source = format!("\t.text\nx:\t{insn}\n");
        assert!(gas("68000", true, &[&source]).is_err(), "{insn}");
        assert!(gas("68040", false, &[&source]).is_ok(), "{insn}");
    }
}

#[test]
fn gas_fpu_directive_holds_for_the_rest_of_its_file() {
    let on = "\t.fpu 68881\n\t.text\n\tfnop\n\tfjeq x\nx:\trts\n";
    assert!(gas("68000", false, &[on]).is_ok());
    assert!(gas("68000", false, &["\t.fpu 68882\n\tfnop\n"]).is_ok());
    for off in [
        "\t.text\n\tfnop\n",
        "\t.text\ny:\tfjeq y\n",
        "\t.text\ny:\tfbeq y\n",
        "\tfnop\n\t.fpu 68881\n",
    ] {
        let e = gas("68000", false, &[on, off]).unwrap_err();
        assert!(e.contains("--fpu"), "{off:?}: {e}");
    }
    let e = gas("68000", false, &["\t.fpu 68040\n"]).unwrap_err();
    assert!(e.contains(".fpu takes"), "{e}");
}
