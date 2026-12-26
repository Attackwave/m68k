//! Cycle counts as inlay hints, and cycle sums over a line range.

use serde::{Deserialize, Serialize};
use tower_lsp::lsp_types::{
    InlayHint, InlayHintLabel, InlayHintTooltip, Position, Range, TextDocumentIdentifier,
};

use crate::document::{Document, ParsedSourceLine};
use m68k_core::cpu_gate::MinCpu;
use m68k_core::cycles::instruction_timing;

/// Timing hints for the instructions on lines `range` covers. `cpu` is the
/// configured model, which a `MACHINE` line in the document overrides.
pub fn compute_inlay_hints(doc: &Document, range: Range, cpu: MinCpu) -> Vec<InlayHint> {
    lines_in(doc, range.start.line, range.end.line, cpu)
        .filter_map(|(cpu, line, raw, mnemonic, size, operands)| {
            let timing = instruction_timing(cpu, mnemonic, size, operands)?;
            Some(InlayHint {
                position: Position::new(line as u32, raw.encode_utf16().count() as u32),
                // Bracketed with a unit, so a count is never read as an
                // operand or a flag (`C` would suggest the carry flag).
                label: InlayHintLabel::String(format!("({} cyc)", timing.label)),
                kind: None,
                text_edits: None,
                tooltip: Some(InlayHintTooltip::String(format!(
                    "{}: {}",
                    cpu.name(),
                    timing.detail
                ))),
                padding_left: Some(true),
                padding_right: None,
                data: None,
            })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleSumParams {
    pub text_document: TextDocumentIdentifier,
    pub start_line: u32,
    pub end_line: u32,
}

/// Sum of the instruction timings on a line range.
#[derive(Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CycleSum {
    pub min: u32,
    /// `None` once any instruction has no upper bound.
    pub max: Option<u32>,
    pub instructions: u32,
    /// Instructions without a timing for the CPU, and unknown macros.
    pub unknown: u32,
    /// CPU model the counts are for; the last one if it changes.
    pub cpu: &'static str,
}

pub fn cycle_sum(doc: &Document, start_line: u32, end_line: u32, cpu: MinCpu) -> CycleSum {
    let mut sum = CycleSum {
        max: Some(0),
        cpu: cpu.name(),
        ..Default::default()
    };
    for (cpu, _, _, mnemonic, size, operands) in lines_in(doc, start_line, end_line, cpu) {
        sum.cpu = cpu.name();
        if mnemonic.is_empty() {
            continue;
        }
        match instruction_timing(cpu, mnemonic, size, operands) {
            Some(t) => {
                sum.instructions += 1;
                sum.min += t.min;
                sum.max = sum.max.zip(t.max).map(|(a, b)| a + b);
            }
            None if is_directive(mnemonic) => {}
            None => sum.unknown += 1,
        }
    }
    sum
}

/// The CPU model in force at the end of `line`, `cpu` being the configured
/// one.
pub(crate) fn cpu_after(line: &ParsedSourceLine, cpu: MinCpu) -> MinCpu {
    let arg = line.operands.first().map(|a| a.trim().to_ascii_lowercase());
    match line.mnemonic.to_ascii_lowercase().as_str() {
        "machine" | "cpu" => match arg.as_deref() {
            Some("any") => MinCpu::Mc68060,
            Some(name) => MinCpu::from_name(name.trim_start_matches("mc")).unwrap_or(cpu),
            None => cpu,
        },
        _ => cpu,
    }
}

/// Whether 68881/68882 instructions are accepted at the end of `line`
/// whatever the CPU, `fpu` being the state before it.
pub(crate) fn fpu_after(line: &ParsedSourceLine, fpu: bool) -> bool {
    if line.mnemonic.eq_ignore_ascii_case("fpu") {
        line.operands.first().is_none_or(|a| a.trim() != "0")
    } else {
        fpu
    }
}

/// The CPU model in force on line `line_idx`.
pub(crate) fn cpu_at(doc: &Document, line_idx: usize, cpu: MinCpu) -> MinCpu {
    doc.parsed_lines
        .iter()
        .take(line_idx)
        .fold(cpu, |cpu, line| cpu_after(line, cpu))
}

type LineParts<'a> = (MinCpu, usize, &'a str, &'a str, &'a str, &'a [String]);

fn lines_in(
    doc: &Document,
    start: u32,
    end: u32,
    cpu: MinCpu,
) -> impl Iterator<Item = LineParts<'_>> {
    let mut cpu = cpu_at(doc, start as usize, cpu);
    doc.parsed_lines
        .iter()
        .skip(start as usize)
        .take((end.saturating_sub(start) + 1) as usize)
        .map(move |l| {
            cpu = cpu_after(l, cpu);
            (
                cpu,
                l.line_idx,
                l.raw.as_str(),
                l.mnemonic.as_str(),
                l.size.as_str(),
                l.operands.as_slice(),
            )
        })
}

/// Directives and data emit no instructions, so they are not "unknown".
fn is_directive(mnemonic: &str) -> bool {
    matches!(
        mnemonic.to_ascii_lowercase().as_str(),
        "dc" | "ds"
            | "dcb"
            | "equ"
            | "set"
            | "="
            | "section"
            | "even"
            | "cnop"
            | "wordsum"
            | "align"
            | "include"
            | "incbin"
            | "incdir"
            | "macro"
            | "endm"
            | "rept"
            | "endr"
            | "if"
            | "ifd"
            | "ifnd"
            | "ifeq"
            | "ifne"
            | "ifgt"
            | "iflt"
            | "ifge"
            | "ifle"
            | "else"
            | "endif"
            | "endc"
            | "org"
            | "rs"
            | "rsreset"
            | "rsset"
            | "so"
            | "opt"
            | "end"
            | "xdef"
            | "xref"
            | "public"
            | "code"
            | "data"
            | "bss"
            | "machine"
            | "cpu"
            | "fpu"
            | "fail"
            | "printt"
            | "printv"
            | "ttl"
            | "idnt"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    fn doc(text: &str) -> Document {
        Document::new(Url::parse("file:///t.s").unwrap(), 1, text.to_string())
    }

    #[test]
    fn hints_sit_at_line_end() {
        let d = doc("start:\n    moveq #0,d0 ; clear\n    dc.w 1\n    rts\n");
        let hints = compute_inlay_hints(
            &d,
            Range::new(Position::new(0, 0), Position::new(3, 0)),
            MinCpu::Mc68000,
        );
        let got: Vec<(u32, u32, String)> = hints
            .into_iter()
            .map(|h| match h.label {
                InlayHintLabel::String(s) => (h.position.line, h.position.character, s),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (1, 23, "(4 cyc)".to_string()),
                (3, 7, "(16 cyc)".to_string())
            ]
        );
    }

    #[test]
    fn sums_ranges_and_counts_unknowns() {
        let d = doc("loop:\n move.w d0,(a0)+\n dbf d7,loop\n dc.w 0\n mystery d0\n");
        assert_eq!(
            cycle_sum(&d, 1, 2, MinCpu::Mc68000),
            CycleSum {
                min: 18,
                max: Some(22),
                instructions: 2,
                unknown: 0,
                cpu: "68000",
            }
        );
        assert_eq!(cycle_sum(&d, 0, 4, MinCpu::Mc68000).unknown, 1);
        let open = doc(" lsl.l d1,d0\n nop\n");
        assert_eq!(cycle_sum(&open, 0, 1, MinCpu::Mc68000).max, None);
    }

    /// Counts follow the configured CPU and the `MACHINE` lines above.
    #[test]
    fn counts_follow_the_cpu() {
        let d = doc(" rts\n machine 68060\n rts\n machine mc68030\n rts\n");
        let labels: Vec<String> = compute_inlay_hints(
            &d,
            Range::new(Position::new(0, 0), Position::new(4, 0)),
            MinCpu::Mc68020,
        )
        .into_iter()
        .map(|h| match h.tooltip {
            Some(InlayHintTooltip::String(s)) => s.split(' ').take(2).collect::<Vec<_>>().join(" "),
            _ => unreachable!(),
        })
        .collect();
        assert_eq!(labels, ["68020: 10", "68060: 7", "68030: 9"]);
        // A range that starts below the directive still sees it.
        let sum = cycle_sum(&d, 2, 2, MinCpu::Mc68000);
        assert_eq!((sum.min, sum.cpu, sum.unknown), (7, "68060", 0));
    }
}
