//! Source code formatting provider for Motorola 68000 assembly files.

use tower_lsp::lsp_types::{FormattingOptions, Position, Range, TextEdit};

use crate::document::{Document, macro_names};
use m68k_asm::assembler::is_directive_name;
use m68k_asm::label_before_call;
use m68k_core::tokens::{comment_start, is_mnemonic, split_line_positional};

/// Configuration options for m68k assembly formatting.
#[derive(Debug, Clone)]
pub struct AsmFormatConfig {
    /// Number of spaces for instruction/directive indentation if no label.
    pub indent_spaces: usize,
    /// Column position where the mnemonic should start (if preceded by a short label).
    pub mnemonic_col: usize,
    /// Column position where operands should start.
    pub operand_col: usize,
    /// Column position where end-of-line comments should be aligned.
    pub comment_col: usize,
    /// Space after comma in operand lists.
    pub space_after_comma: bool,
}

impl Default for AsmFormatConfig {
    fn default() -> Self {
        Self {
            indent_spaces: 4,
            mnemonic_col: 12,
            operand_col: 20,
            comment_col: 40,
            space_after_comma: true,
        }
    }
}

/// Compute document formatting edits.
pub fn compute_formatting(doc: &Document, options: &FormattingOptions) -> Vec<TextEdit> {
    let config = AsmFormatConfig {
        // Client-supplied; an absurd width would size the indent string.
        indent_spaces: options.tab_size.min(32) as usize,
        ..Default::default()
    };

    let formatted_text = format_source(&doc.text, &config);

    if formatted_text == doc.text {
        return Vec::new();
    }

    // The edit replaces the whole text, so it ends after the last
    // character, past a trailing newline. Ending at the last line's end
    // left that newline in place and every format added a blank line.
    let end_line = doc.text.matches('\n').count() as u32;
    let end_char = doc
        .text
        .rsplit('\n')
        .next()
        .map_or(0, |last| last.encode_utf16().count()) as u32;

    vec![TextEdit {
        range: Range {
            start: Position {
                line: 0,
                character: 0,
            },
            end: Position {
                line: end_line,
                character: end_char,
            },
        },
        new_text: formatted_text,
    }]
}

/// Format a complete assembly source string.
///
/// Only layout changes: a line whose tokens would come out different is
/// kept as written.
pub fn format_source(source: &str, config: &AsmFormatConfig) -> String {
    let mut output = Vec::new();
    let macros = macro_names(source);
    let is_macro = |name: &str| macros.contains(name);

    for line in source.lines() {
        let trimmed = line.trim();

        // Preserve empty lines
        if trimmed.is_empty() {
            output.push(String::new());
            continue;
        }

        // Preserve comment-only lines
        if trimmed.starts_with(';') || trimmed.starts_with('*') {
            output.push(line.trim_end().to_string());
            continue;
        }

        // Extract comment from end of line if present
        let (code_part, comment_part) = match comment_start(line) {
            Some(at) => (&line[..at], Some(line[at..].trim_end())),
            None => (line, None),
        };

        // `label call args`: the label gets the colon it lacks.
        let with_colon = label_before_call(code_part, is_macro)
            .map(|end| format!("{}:{}", &code_part[..end], &code_part[end..]));
        let code_part = with_colon.as_deref().unwrap_or(code_part);
        let parts = split_line_positional(code_part);
        let (label, mnemonic, size, operands) = parts.clone();

        // In a macro body a label or an instruction can depend on the
        // arguments (`Loop\@:`, `\1 rts`), and only the expansion shows
        // which of the two it is.
        let depends_on_arguments = code_part
            .split_whitespace()
            .next()
            .is_some_and(|word| word.contains('\\'));
        // In column 1 an unknown word is a label or a macro, both of which
        // an included file may tell apart.
        let unknown = label.is_none()
            && !code_part.starts_with(char::is_whitespace)
            && !is_mnemonic(&mnemonic)
            && !is_directive_name(&mnemonic)
            && !is_macro(&mnemonic);
        if depends_on_arguments || unknown || (mnemonic.is_empty() && label.is_none()) {
            output.push(line.trim_end().to_string());
            continue;
        }

        let mut formatted_line = String::new();

        // 1. Label
        if let Some(lbl) = label {
            let had_colon = code_part
                .trim_start()
                .strip_prefix(lbl.as_str())
                .is_some_and(|rest| rest.starts_with(':'));
            formatted_line.push_str(&lbl);
            // Keep the colon the source wrote, and add one before an
            // instruction on the same line.
            if !lbl.ends_with(':') && (had_colon || !mnemonic.is_empty()) {
                formatted_line.push(':');
            }
        }

        // 2. Mnemonic & size
        if !mnemonic.is_empty() {
            let mnem_with_size = if !size.is_empty() {
                format!("{}.{}", mnemonic, size)
            } else {
                mnemonic
            };

            if formatted_line.is_empty() {
                // Indent with config spaces
                let pad = " ".repeat(config.indent_spaces);
                formatted_line.push_str(&pad);
            } else {
                // Pad from label to mnemonic column
                let current_len = formatted_line.len();
                if current_len < config.mnemonic_col {
                    let pad = " ".repeat(config.mnemonic_col - current_len);
                    formatted_line.push_str(&pad);
                } else {
                    formatted_line.push(' ');
                }
            }

            formatted_line.push_str(&mnem_with_size);

            // 3. Operands
            if !operands.is_empty() {
                let sep = if config.space_after_comma { ", " } else { "," };
                let ops_str = operands.join(sep);

                let current_len = formatted_line.len();
                if current_len < config.operand_col {
                    let pad = " ".repeat(config.operand_col - current_len);
                    formatted_line.push_str(&pad);
                } else {
                    formatted_line.push(' ');
                }

                formatted_line.push_str(&ops_str);
            }
        }

        if split_line_positional(&formatted_line) != parts {
            output.push(line.trim_end().to_string());
            continue;
        }

        // 4. End-of-line comment
        if let Some(comment) = comment_part {
            let current_len = formatted_line.len();
            if current_len < config.comment_col {
                let pad = " ".repeat(config.comment_col - current_len);
                formatted_line.push_str(&pad);
            } else {
                formatted_line.push_str("  ");
            }
            formatted_line.push_str(comment);
        }

        output.push(formatted_line.trim_end().to_string());
    }

    let mut result = output.join("\n");
    if source.ends_with('\n') {
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_document_edit_ends_after_the_trailing_newline() {
        let uri = tower_lsp::lsp_types::Url::parse("file:///t.s").unwrap();
        let doc = Document::new(uri, 1, "start:\n  MOVE.L d0,d1\n  rts\n".to_string());
        let options = FormattingOptions {
            tab_size: 4,
            insert_spaces: true,
            ..Default::default()
        };
        let edits = compute_formatting(&doc, &options);
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].range.end,
            Position {
                line: 3,
                character: 0
            }
        );
        assert!(edits[0].new_text.ends_with("rts\n"));
    }

    #[test]
    fn test_format_source() {
        let src = "START:\n move.w #1,d0 ; set d0\n.loop: dbra d0,.loop\n rts\n";
        let config = AsmFormatConfig::default();
        let formatted = format_source(src, &config);

        assert!(formatted.contains("    move.w          #1, d0"));
        assert!(formatted.contains("; set d0"));
        assert!(formatted.contains("    rts"));
        assert!(formatted.starts_with("START:\n"), "{formatted}");
        assert!(formatted.ends_with("rts\n") && !formatted.ends_with("\n\n"));
    }

    /// A word alone in column 1 is a label for the assembler, whatever it
    /// is called; a label built from macro arguments keeps its spelling.
    #[test]
    fn format_keeps_labels_and_comments() {
        let config = AsmFormatConfig::default();
        for kept in [
            "reset:",
            "reset",
            "END",
            "Loop\\@: dbra d0,Loop\\@",
            "\\1 rts",
        ] {
            assert_eq!(format_source(kept, &config), kept);
        }
        let formatted = format_source("FOO EQU 4    * the answer\n move.l A*2,d0\n", &config);
        let mut lines = formatted.lines();
        assert!(lines.next().unwrap().ends_with(" * the answer"));
        assert!(lines.next().unwrap().ends_with("A*2, d0"));
        assert_eq!(format_source(&formatted, &config), formatted);
    }

    /// Dropping an empty macro argument would move the later ones up.
    #[test]
    fn format_keeps_empty_macro_arguments() {
        let config = AsmFormatConfig::default();
        let formatted = format_source(" T4 ,,5\n T4 <a,b>,,c ; note\n T4 1,\n", &config);
        let operands: Vec<&str> = formatted
            .lines()
            .map(|l| l.split(';').next().unwrap().trim())
            .map(|l| l.split_once(' ').unwrap().1.trim())
            .collect();
        assert_eq!(operands, [", , 5", "<a,b>, , c", "1,"], "{formatted}");
        assert_eq!(format_source(&formatted, &config), formatted);
    }

    #[test]
    fn a_label_before_a_macro_call_stays_a_label() {
        let src = "m2 macro\n moveq #\\1,d0\n endm\nlab m2 3\nhere other 4\n";
        let out = format_source(src, &AsmFormatConfig::default());
        let call: Vec<&str> = out.lines().nth(3).unwrap().split_whitespace().collect();
        assert_eq!(call, ["lab:", "m2", "3"]);
        assert!(out.contains("\nhere other 4"), "{out}");
    }
}
