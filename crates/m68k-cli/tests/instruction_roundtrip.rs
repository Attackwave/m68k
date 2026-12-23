//! MMU, MOVEC and long branch instructions the disassembler decodes have to assemble back to the
//! bytes they came from, on the same CPU. `m68k-disasm --source` falls back to
//! `DC.B` where that fails, so a gap here costs readability, not bytes.

use std::collections::HashMap;

use m68k_asm::assembler::Assembler;
use m68k_core::addressing::InstructionStream;
use m68k_disasm::decoder::{DecodeResult, decode_next};

/// Decode `words` and assemble the text again. `None` when it round-trips
/// or is data, else what went wrong.
fn check(asm: &mut Assembler, words: &[u16], cpu: &str) -> Option<String> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let mut stream = InstructionStream::new(&bytes, 0x1000);
    let Ok((_, DecodeResult::Instruction(instr))) = decode_next(&mut stream, cpu) else {
        return None;
    };
    let text = instr.format(&HashMap::new());
    asm.set_cpu(cpu);
    let back = asm.assemble_bytes(&format!("\t{text}\n"));
    let want = &instr.raw_bytes;
    match back {
        Ok(got) if got == *want => None,
        Ok(got) => Some(format!("{want:02x?} `{text}` -> {got:02x?}")),
        Err(e) => Some(format!("{want:02x?} `{text}`: {}", e.message)),
    }
}

#[test]
fn mmu_extension_words_round_trip() {
    let mut asm = Assembler::new(0x1000);
    asm.set_analysis(false);
    for cpu in ["68020", "68030", "68040"] {
        for op in [0xF000u16, 0xF010, 0xF028, 0xF039, 0xF040, 0xF048, 0xF07B] {
            let failures: Vec<String> = (0..=0xFFFFu16)
                .filter_map(|ext| check(&mut asm, &[op, ext, 4, 8, 12], cpu))
                .collect();
            let first = failures.first();
            assert!(
                first.is_none(),
                "{cpu} {op:04X}: {} fail, {first:?}",
                failures.len()
            );
        }
    }
}

#[test]
fn control_registers_and_long_branches_round_trip() {
    let mut asm = Assembler::new(0x1000);
    for cpu in ["68010", "68020", "68030", "68040", "68060"] {
        for cr in 0..=0xFFFu16 {
            for op in [0x4E7A, 0x4E7B] {
                assert_eq!(check(&mut asm, &[op, 0x9000 | cr], cpu), None, "{cpu}");
            }
        }
    }
    for op in (0x60FF..=0x6FFFu16).step_by(0x100) {
        assert_eq!(check(&mut asm, &[op, 0, 0x10], "68020"), None);
    }
}

#[test]
fn fpu_bitfield_and_long_muldiv_words_round_trip() {
    let mut asm = Assembler::new(0x1000);
    asm.set_analysis(false);
    for cpu in ["68020", "68040"] {
        for op in [
            0xF200u16, 0xF210, 0xF218, 0xF220, 0xE9D0, 0xEFC1, 0x4C10, 0x4C41,
        ] {
            for ext in 0..=0xFFFFu16 {
                // MUL.L ignores Dh without a 64-bit result; the assembler
                // repeats Dl there (GNU as writes 0).
                let is_mul = op & 0xFFC0 == 0x4C00;
                let ext = if is_mul && ext & 0x0400 == 0 {
                    ext & !7 | ext >> 12 & 7
                } else {
                    ext
                };
                let words = [op, ext, 4, 8, 12, 16, 20, 24];
                assert_eq!(check(&mut asm, &words, cpu), None, "{cpu}");
            }
        }
    }
}
