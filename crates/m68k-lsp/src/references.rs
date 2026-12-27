//! Reference search provider (Find All References) for labels, constants, and macros.

use tower_lsp::lsp_types::{Location, Position, Range};

use m68k_core::tokens::comment_start;

use crate::document::{Document, byte_to_utf16_col, local_key};
use m68k_core::tokens::is_local_label;

/// Compute all reference locations for the symbol under the cursor.
pub fn compute_references(
    doc: &Document,
    pos: Position,
    include_declaration: bool,
) -> Vec<Location> {
    references_in(doc, &[], pos, include_declaration)
}

/// Like [`compute_references`], also searching `others`, the rest of the
/// program's files.
pub fn references_in(
    doc: &Document,
    others: &[&Document],
    pos: Position,
    include_declaration: bool,
) -> Vec<Location> {
    let mut locations = Vec::new();

    let word_info = match doc.get_word_at_position(pos) {
        Some(w) => w,
        None => return locations,
    };

    let target = word_info.word.trim();
    if target.is_empty() {
        return locations;
    }
    // A local label is the same symbol only within its own scope.
    let key = doc.key_at(target, word_info.line_idx);
    let files = || std::iter::once(doc).chain(others.iter().copied());
    // Macro names are case-insensitive, unlike labels.
    let macro_name = target.to_ascii_lowercase();
    let is_macro = files().any(|f| f.macros.contains_key(&macro_name));
    let is_defined = |key: &str| files().any(|f| f.symbols.contains_key(key));
    for file in files() {
        // Another file has scopes of its own: it can name the local label
        // of this one only together with its routine.
        let whole_words = file.uri == doc.uri || !is_local_label(target);
        search(
            file,
            target,
            &key,
            whole_words,
            is_macro,
            &is_defined,
            include_declaration,
            &mut locations,
        );
    }
    locations
}

/// Add the occurrences of the symbol `target`, called `key` in its scope, in
/// one file.
#[allow(clippy::too_many_arguments)]
fn search(
    doc: &Document,
    target: &str,
    key: &str,
    whole_words: bool,
    is_macro: bool,
    is_defined: &dyn Fn(&str) -> bool,
    include_declaration: bool,
    locations: &mut Vec<Location>,
) {
    let declaration = doc.symbols.get(key);
    let is_ident = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '$');

    for (line_idx, line) in doc.lines.iter().enumerate() {
        let in_scope = whole_words && doc.key_at(target, line_idx) == key;
        let code_end = comment_start(line).unwrap_or(line.len());
        let parsed = &doc.parsed_lines[line_idx];
        let is_call = is_macro
            && (parsed.mnemonic.eq_ignore_ascii_case(target)
                || parsed.mnemonic == "macro"
                    && (parsed.label.as_deref())
                        .is_some_and(|name| name.eq_ignore_ascii_case(target)));
        let folded = line.to_ascii_lowercase();
        let occurrences: Vec<usize> = if is_call {
            let target = target.to_ascii_lowercase();
            folded.match_indices(&target).map(|(at, _)| at).collect()
        } else {
            line.match_indices(target).map(|(at, _)| at).collect()
        };
        for actual_idx in occurrences {
            // A name inside a comment or a string literal is text, not a
            // reference: renaming it would rewrite data the program emits.
            if actual_idx >= code_end || inside_quotes(&line[..actual_idx]) {
                continue;
            }
            let end = actual_idx + target.len();
            let whole_word = !line[..actual_idx].chars().next_back().is_some_and(is_ident)
                && !without_size(&line[end..]).starts_with(is_ident);
            if !(whole_word && in_scope
                || in_qualified_name(is_defined, line, actual_idx, target, key))
            {
                continue;
            }
            let is_declaration =
                declaration.is_some_and(|s| s.line_idx == line_idx && s.character == actual_idx);
            if is_declaration && !include_declaration {
                continue;
            }
            locations.push(Location {
                uri: doc.uri.clone(),
                range: Range {
                    start: Position {
                        line: line_idx as u32,
                        character: byte_to_utf16_col(line, actual_idx),
                    },
                    end: Position {
                        line: line_idx as u32,
                        character: byte_to_utf16_col(line, end),
                    },
                },
            });
        }
    }
}

/// Whether `target` at `at` is one half of a local label written with its
/// scope (`Main.loop`): the scope itself or the label `key`.
fn in_qualified_name(
    is_defined: &dyn Fn(&str) -> bool,
    line: &str,
    at: usize,
    target: &str,
    key: &str,
) -> bool {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.');
    let start = line[..at].trim_end_matches(part).len();
    let rest = &line[start..];
    let word = &rest[..rest.find(|c| !part(c)).unwrap_or(rest.len())];
    let Some(dot) = word.rfind('.').filter(|dot| *dot > 0) else {
        return false;
    };
    let (scope, local) = word.split_at(dot);
    let qualified = local_key(Some(scope), local);
    let is_half = if is_local_label(target) {
        at == start + dot && target == local && qualified == key
    } else {
        at == start && target == scope && scope == key
    };
    is_half && is_defined(&qualified)
}

/// `rest` of a line without the size suffix it begins with (`Foo.w`).
fn without_size(rest: &str) -> &str {
    rest.strip_prefix('.')
        .and_then(|r| r.strip_prefix(['b', 'w', 'l', 's', 'B', 'W', 'L', 'S']))
        .unwrap_or(rest)
}

/// Whether the end of `prefix` lies inside a quoted string.
fn inside_quotes(prefix: &str) -> bool {
    let mut quote = None;
    for c in prefix.chars() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            _ => {}
        }
    }
    quote.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    /// Each routine's `.loop` is its own symbol: definition, references,
    /// rename and completion stay within the routine the cursor is in.
    #[test]
    fn local_labels_are_scoped_to_their_routine() {
        let uri = Url::parse("file:///test.s").unwrap();
        let src = "A:\n.loop:\tbra.s\t.loop\nB:\n.loop:\tdbra\td0,.loop\nV:\tdc.l\tA\n";
        let doc = Document::new(uri.clone(), 1, src.to_string());
        let at = |line, character| Position { line, character };

        let def = crate::definition::compute_definition(&doc, at(1, 14), None);
        let Some(tower_lsp::lsp_types::GotoDefinitionResponse::Scalar(loc)) = def else {
            panic!("{def:?}");
        };
        assert_eq!(loc.range.start.line, 1);

        let lines: Vec<u32> = compute_references(&doc, at(1, 2), true)
            .iter()
            .map(|l| l.range.start.line)
            .collect();
        assert_eq!(lines, [1, 1]);

        let symbols = crate::symbols::compute_document_symbols(&doc);
        let tower_lsp::lsp_types::DocumentSymbolResponse::Nested(symbols) = symbols else {
            panic!();
        };
        let mut loops: Vec<u32> = symbols
            .iter()
            .filter(|s| s.name == ".loop")
            .map(|s| s.range.start.line)
            .collect();
        loops.sort();
        assert_eq!(loops, [1, 3]);

        // Renaming onto a name already defined would merge two symbols.
        assert!(crate::rename::compute_rename(&doc, at(4, 1), "B").is_none());
        assert!(crate::rename::compute_rename(&doc, at(4, 1), "W").is_some());

        let tower_lsp::lsp_types::CompletionResponse::Array(items) =
            crate::completion::compute_completion(&doc, at(3, 10))
        else {
            panic!();
        };
        let locals: Vec<&str> = items
            .iter()
            .map(|i| i.label.as_str())
            .filter(|l| l.contains("loop"))
            .collect();
        assert_eq!(locals, [".loop"]);
    }

    #[test]
    fn test_compute_references() {
        let uri = Url::parse("file:///test.s").unwrap();
        let src = "START:\n    bra     Loop\nLoop:\n    dbra    d0,Loop\n    rts\n";
        let doc = Document::new(uri, 1, src.to_string());

        let refs = compute_references(
            &doc,
            Position {
                line: 2,
                character: 1,
            },
            true,
        );

        assert_eq!(
            refs.len(),
            3,
            "Expected 3 occurrences of 'Loop', found: {:?}",
            refs
        );
    }

    /// Sized operands, macro calls in any case, and local labels on both
    /// sides of a macro definition are uses of the symbol.
    #[test]
    fn rename_reaches_every_use() {
        let rename = |src: &str, line, new: &str| {
            let doc = Document::new(Url::parse("file:///t.s").unwrap(), 1, src.to_string());
            let at = Position::new(line, 1);
            let edit = crate::rename::compute_rename(&doc, at, new)?;
            Some(edit.changes.unwrap().into_values().next().unwrap().len())
        };
        let sized = "Foo: dc.w 1\n move.w Foo.w,d1\n move.w (Foo.l,pc),d0\n lea Foo.x,a0\n";
        assert_eq!(rename(sized, 0, "Bar"), Some(3));
        let doc = Document::new(Url::parse("file:///t.s").unwrap(), 1, sized.to_string());
        assert_eq!(compute_references(&doc, Position::new(1, 9), true).len(), 3);
        let call = "Mac macro\n nop\n endm\n MAC\n mac.w 1\n";
        assert_eq!(rename(call, 0, "Bar"), Some(3));
        let scope = "A: nop\n.l: nop\nm macro\n endm\n bra .l\n";
        assert_eq!(rename(scope, 1, ".k"), Some(2));
        // Names that mean something else, or change the scope.
        for name in ["d0", "SP", "nop", "dc", ".l"] {
            assert_eq!(rename(sized, 0, name), None, "{name}");
        }
        assert_eq!(rename(" moveq #10,d0\n", 0, "x"), None);
        let number = Document::new(
            Url::parse("file:///t.s").unwrap(),
            1,
            " moveq #10,d0\n".into(),
        );
        assert!(crate::rename::prepare_rename(&number, Position::new(0, 9)).is_none());
    }

    #[test]
    fn references_skip_comments_and_strings() {
        let src = "Lbl:\n bra Lbl ; Größe Lbl\n; Lbl\n* Lbl\n dc.b \"Lbl\",0\n dc.l Lbl\n";
        let doc = Document::new(Url::parse("file:///t.s").unwrap(), 1, src.to_string());
        let refs = compute_references(&doc, Position::new(0, 0), true);
        let lines: Vec<u32> = refs.iter().map(|l| l.range.start.line).collect();
        assert_eq!(lines, [0, 1, 5]);
        assert_eq!(refs[1].range.start.character, 5);
    }
}
