//! Document state management, line indexing, and token position resolution.

use std::collections::{HashMap, HashSet};
use tower_lsp::lsp_types::{Position, Range, Url};

use m68k_asm::label_before_call;
use m68k_core::tokens::{is_local_label, is_mnemonic, is_valid_ident, split_line};

/// The semantic classification of a word under the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordKind {
    Mnemonic,
    Directive,
    Register,
    Lvo,
    Label,
    Unknown,
}

/// Information about a word located at a specific text position.
#[derive(Debug, Clone)]
pub struct WordAtPosition {
    pub word: String,
    pub range: Range,
    pub kind: WordKind,
    pub line_idx: usize,
    pub raw_line: String,
    pub mnemonic: String,
    pub size: String,
    pub operands: Vec<String>,
}

/// A parsed representation of a source line for fast IDE queries.
#[derive(Debug, Clone)]
pub struct ParsedSourceLine {
    pub line_idx: usize,
    pub label: Option<String>,
    pub mnemonic: String,
    pub size: String,
    pub operands: Vec<String>,
    pub raw: String,
}

/// A discovered symbol in the document (label, equate, macro, section).
#[derive(Debug, Clone)]
pub struct SymbolDef {
    pub name: String,
    pub line_idx: usize,
    /// Byte offset of the name in its line.
    pub character: usize,
    /// Start and end of the name in the line, as LSP counts columns.
    pub columns: (u32, u32),
    pub kind: SymbolDefKind,
    pub value_str: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolDefKind {
    Label,
    Equate,
    Macro,
    Section,
}

/// Byte offset of the UTF-16 column `col` in `line`, as LSP positions count
/// columns. `None` past the end of the line or inside a surrogate pair, so a
/// client's column can never slice a line inside a character.
pub fn utf16_col_to_byte(line: &str, col: u32) -> Option<usize> {
    let mut units = 0u32;
    for (byte, ch) in line.char_indices() {
        if units == col {
            return Some(byte);
        }
        units += ch.len_utf16() as u32;
        if units > col {
            return None;
        }
    }
    (units == col).then_some(line.len())
}

/// UTF-16 column of byte offset `byte` (a char boundary) in `line`.
pub fn byte_to_utf16_col(line: &str, byte: usize) -> u32 {
    line[..byte].encode_utf16().count() as u32
}

/// An open text document managed by the language server.
#[derive(Debug, Clone)]
pub struct Document {
    pub uri: Url,
    pub version: i32,
    pub text: String,
    pub lines: Vec<String>,
    pub parsed_lines: Vec<ParsedSourceLine>,
    /// Symbols by name; a local label under `Global@name`, the global
    /// label it belongs to and its name without the dot.
    pub symbols: HashMap<String, SymbolDef>,
    pub macros: HashMap<String, SymbolDef>,
    /// The global label in effect on each line: the scope its local
    /// labels belong to.
    pub scopes: Vec<Option<String>>,
}

impl Document {
    /// Create a new document and parse its symbols.
    pub fn new(uri: Url, version: i32, text: String) -> Self {
        let mut doc = Self {
            uri,
            version,
            text: String::new(),
            lines: Vec::new(),
            parsed_lines: Vec::new(),
            symbols: HashMap::new(),
            macros: HashMap::new(),
            scopes: Vec::new(),
        };
        doc.update_text(version, text);
        doc
    }

    /// Update the document text and rebuild symbol indices.
    pub fn update_text(&mut self, version: i32, text: String) {
        self.version = version;
        self.text = text;
        self.lines = self.text.lines().map(|s| s.to_string()).collect();
        // Ensure at least an empty line if text is empty
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }

        self.parsed_lines.clear();
        self.symbols.clear();
        self.macros.clear();
        self.scopes.clear();

        let mut current_global_label: Option<String> = None;
        // The label before a macro definition: its body belongs to the calls.
        let mut outside_macro: Option<Option<String>> = None;
        let macro_names = macro_names(&self.text);

        for (idx, raw_line) in self.lines.iter().enumerate() {
            let (label, mnemonic, size, operands) =
                match label_before_call(raw_line, |name| macro_names.contains(name)) {
                    Some(end) => split_line(&format!("{}:{}", &raw_line[..end], &raw_line[end..])),
                    None => split_line(raw_line),
                };
            if mnemonic == "macro" {
                outside_macro.get_or_insert_with(|| current_global_label.clone());
            } else if mnemonic == "endm"
                && let Some(label) = outside_macro.take()
            {
                current_global_label = label;
            }

            if let Some(ref lbl) = label {
                let char_idx = raw_line.find(lbl).unwrap_or(0);
                let is_local = is_local_label(lbl);

                // What names a value or a macro is no address: the labels
                // below it still belong to the global label above.
                let names_a_value = matches!(
                    mnemonic.as_str(),
                    "equ" | "=" | "set" | "rs" | "equr" | "reg" | "macro"
                );
                if !is_local && !names_a_value {
                    current_global_label = Some(lbl.clone());
                }
                let qualified_name = local_key(current_global_label.as_deref(), lbl);

                let sym_kind = if mnemonic.eq_ignore_ascii_case("equ") || mnemonic == "=" {
                    SymbolDefKind::Equate
                } else if mnemonic.eq_ignore_ascii_case("macro") {
                    SymbolDefKind::Macro
                } else if mnemonic.eq_ignore_ascii_case("section") {
                    SymbolDefKind::Section
                } else {
                    SymbolDefKind::Label
                };

                let value_str = if sym_kind == SymbolDefKind::Equate && !operands.is_empty() {
                    Some(operands.join(", "))
                } else {
                    None
                };

                let sym = SymbolDef {
                    name: lbl.clone(),
                    line_idx: idx,
                    character: char_idx,
                    columns: (
                        byte_to_utf16_col(raw_line, char_idx),
                        byte_to_utf16_col(raw_line, char_idx + lbl.len()),
                    ),
                    kind: sym_kind,
                    value_str,
                };

                if sym_kind == SymbolDefKind::Macro {
                    self.macros.insert(lbl.to_ascii_lowercase(), sym.clone());
                }
                self.symbols.insert(qualified_name, sym);
            }
            self.scopes.push(current_global_label.clone());

            self.parsed_lines.push(ParsedSourceLine {
                line_idx: idx,
                label,
                mnemonic,
                size,
                operands,
                raw: raw_line.clone(),
            });
        }
    }

    /// The symbol `name` means on line `line_idx`: a local label is looked
    /// up in the scope of that line, so two routines can each have a
    /// `.loop` of their own.
    pub fn lookup(&self, name: &str, line_idx: usize) -> Option<&SymbolDef> {
        self.symbols.get(&self.key_at(name, line_idx))
    }

    /// The key `name` has in [`Self::symbols`] when used on `line_idx`.
    pub fn key_at(&self, name: &str, line_idx: usize) -> String {
        let scope = self.scopes.get(line_idx).cloned().flatten();
        local_key(scope.as_deref(), name)
    }

    /// Retrieve the word and its semantic context at a given position.
    pub fn get_word_at_position(&self, pos: Position) -> Option<WordAtPosition> {
        let line_idx = pos.line as usize;

        let raw_line = self.lines.get(line_idx)?;
        if raw_line.is_empty() {
            return None;
        }

        // LSP columns count UTF-16 code units; work in chars here.
        let byte = utf16_col_to_byte(raw_line, pos.character)?;
        let char_idx = raw_line[..byte].chars().count();
        let chars: Vec<char> = raw_line.chars().collect();
        let utf16_col = |idx: usize| chars[..idx].iter().map(|c| c.len_utf16()).sum::<usize>();

        let is_word_char =
            |c: char| c.is_alphanumeric() || c == '_' || c == '.' || c == '$' || c == '@';

        let mut start = char_idx;
        while start > 0 && start <= chars.len() && is_word_char(chars[start - 1]) {
            start -= 1;
        }

        let mut end = char_idx;
        while end < chars.len() && is_word_char(chars[end]) {
            end += 1;
        }

        if start == end {
            return None;
        }

        let mut word: String = chars[start..end].iter().collect();
        let parsed = self.parsed_lines.get(line_idx)?;
        // `Foo.w` is the symbol `Foo` with an address size.
        if let Some((name, "b" | "w" | "l" | "B" | "W" | "L")) = word.rsplit_once('.')
            && self.lookup(&word, line_idx).is_none()
            && self.lookup(name, line_idx).is_some()
        {
            word = name.to_string();
            end -= 2;
        }

        let kind = self.classify_word(&word, parsed);

        Some(WordAtPosition {
            word,
            range: Range {
                start: Position {
                    line: pos.line,
                    character: utf16_col(start) as u32,
                },
                end: Position {
                    line: pos.line,
                    character: utf16_col(end) as u32,
                },
            },
            kind,
            line_idx,
            raw_line: raw_line.clone(),
            mnemonic: parsed.mnemonic.clone(),
            size: parsed.size.clone(),
            operands: parsed.operands.clone(),
        })
    }

    fn classify_word(&self, word: &str, parsed: &ParsedSourceLine) -> WordKind {
        let lower = word.to_ascii_lowercase();

        if is_register(&lower) {
            return WordKind::Register;
        }

        if lower.starts_with("_lvo") {
            return WordKind::Lvo;
        }

        if parsed.mnemonic.eq_ignore_ascii_case(word)
            || parsed
                .mnemonic
                .eq_ignore_ascii_case(word.split('.').next().unwrap_or(word))
        {
            if is_mnemonic(&parsed.mnemonic) {
                return WordKind::Mnemonic;
            }
            if crate::analysis::directives_docs::lookup_directive(&parsed.mnemonic).is_some() {
                return WordKind::Directive;
            }
        }

        if is_mnemonic(&lower) {
            return WordKind::Mnemonic;
        }

        if crate::analysis::directives_docs::lookup_directive(&lower).is_some() {
            return WordKind::Directive;
        }

        if is_valid_ident(word) {
            return WordKind::Label;
        }

        WordKind::Unknown
    }
}

/// The names of the macros defined in `source`, in lower case.
pub(crate) fn macro_names(source: &str) -> HashSet<String> {
    source
        .lines()
        .map(split_line)
        .filter(|(_, mnemonic, ..)| mnemonic == "macro")
        .filter_map(|(label, ..)| Some(label?.to_lowercase()))
        .collect()
}

/// Key of `name` in [`Document::symbols`] within the scope of `global`.
pub(crate) fn local_key(global: Option<&str>, name: &str) -> String {
    match global {
        Some(global) if is_local_label(name) => {
            format!("{global}@{}", name.trim_start_matches('.'))
        }
        _ => name.to_string(),
    }
}

/// Check if a lowercase string is a 68k register name.
pub fn is_register(s: &str) -> bool {
    matches!(
        s,
        "d0" | "d1"
            | "d2"
            | "d3"
            | "d4"
            | "d5"
            | "d6"
            | "d7"
            | "a0"
            | "a1"
            | "a2"
            | "a3"
            | "a4"
            | "a5"
            | "a6"
            | "a7"
            | "sp"
            | "pc"
            | "sr"
            | "ccr"
            | "usp"
            | "ssp"
            | "msp"
            | "isp"
            | "vbr"
            | "cacr"
            | "caar"
            | "sfc"
            | "dfc"
            | "fp0"
            | "fp1"
            | "fp2"
            | "fp3"
            | "fp4"
            | "fp5"
            | "fp6"
            | "fp7"
            | "fpcr"
            | "fpsr"
            | "fpiar"
    )
}

#[cfg(test)]
mod tests {

    #[test]
    fn utf16_columns_never_split_a_character() {
        let line = " nop ; 😀 é";
        assert_eq!(utf16_col_to_byte(line, 7), Some(7));
        assert_eq!(utf16_col_to_byte(line, 8), None); // inside the surrogate pair
        assert_eq!(utf16_col_to_byte(line, 9), Some(11));
        assert_eq!(utf16_col_to_byte(line, 11), Some(line.len()));
        assert_eq!(utf16_col_to_byte(line, 12), None);
        assert_eq!(byte_to_utf16_col(line, 11), 9);

        // Positions after non-ASCII text used to panic or be off.
        let uri = Url::parse("file:///t.s").unwrap();
        let doc = Document::new(uri, 1, " move.l #'é',d0 ; 😀\nLbl: nop\n".to_string());
        for col in 0..24 {
            let pos = Position::new(0, col);
            let _ = crate::signature::compute_signature_help(&doc, pos);
            let _ = doc.get_word_at_position(pos);
        }
        let w = doc.get_word_at_position(Position::new(0, 13)).unwrap();
        assert_eq!(w.word, "d0");
        assert_eq!((w.range.start.character, w.range.end.character), (13, 15));
    }
    use super::*;

    #[test]
    fn test_document_parsing() {
        let uri = Url::parse("file:///test.s").unwrap();
        let src = "START:\n    move.w  #1,d0\n.loop:\n    dbra    d0,.loop\n    rts\n";
        let doc = Document::new(uri, 1, src.to_string());

        assert_eq!(doc.lines.len(), 5);
        assert!(doc.symbols.contains_key("START"));
        assert!(doc.symbols.contains_key("START@loop"));
        assert_eq!(doc.lookup(".loop", 3).unwrap().line_idx, 2);
    }

    #[test]
    fn test_word_at_position() {
        let uri = Url::parse("file:///test.s").unwrap();
        let src = "    move.w  #$1234,d0\n";
        let doc = Document::new(uri, 1, src.to_string());

        let word_info = doc
            .get_word_at_position(Position {
                line: 0,
                character: 6,
            })
            .expect("should find word");

        assert_eq!(word_info.word, "move.w");
        assert_eq!(word_info.kind, WordKind::Mnemonic);
    }
}
