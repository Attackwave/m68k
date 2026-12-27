//! Rename refactoring provider for labels, constants, and macros.

use std::collections::HashMap;
use std::path::Path;
use tower_lsp::lsp_types::{Position, Range, TextEdit, WorkspaceEdit};

use m68k_core::tokens::{is_local_label, is_mnemonic, is_valid_ident};

use crate::analysis::directives_docs::lookup_directive;
use crate::document::{Document, WordKind, is_register};
use crate::program::Programs;
use crate::references::references_in;

/// Check if the symbol at position can be renamed.
pub fn prepare_rename(doc: &Document, pos: Position) -> Option<Range> {
    prepare_rename_in(doc, &[], pos)
}

/// Like [`prepare_rename`], for a symbol that may be defined in `others`, the
/// rest of the program's files.
pub fn prepare_rename_in(doc: &Document, others: &[&Document], pos: Position) -> Option<Range> {
    let word_info = doc.get_word_at_position(pos)?;

    // Can only rename labels, symbols, or equates (not keywords, registers, LVOs)
    if word_info.kind == WordKind::Register
        || word_info.kind == WordKind::Mnemonic
        || word_info.kind == WordKind::Directive
        || word_info.kind == WordKind::Lvo
    {
        return None;
    }

    // A number, or a name the program does not define.
    let known = is_defined(doc, others, &word_info.word, word_info.line_idx);
    known.then_some(word_info.range)
}

/// Whether `name`, on a line of `doc`, is a symbol or macro of the program.
fn is_defined(doc: &Document, others: &[&Document], name: &str, line: usize) -> bool {
    let key = doc.key_at(name, line);
    let macro_name = name.to_ascii_lowercase();
    std::iter::once(doc)
        .chain(others.iter().copied())
        .any(|f| f.symbols.contains_key(&key) || f.macros.contains_key(&macro_name))
}

/// Rename in every file of the programs `doc` belongs to. `Err` says why a
/// rename would be incomplete, `Ok(None)` that there is nothing to rename or
/// the new name will not do. Files outside `root` are not edited.
pub fn rename_in(
    doc: &Document,
    programs: &Programs,
    root: Option<&Path>,
    pos: Position,
    new_name: &str,
) -> Result<Option<WorkspaceEdit>, String> {
    let word = doc.get_word_at_position(pos);
    if let Some(word) = word
        && is_local_label(&word.word)
        && is_local_label(&doc.key_at(&word.word, word.line_idx))
        && programs.is_included(doc)
    {
        // The label belongs to a routine of the including file.
        return Ok(None);
    }
    let mut others = programs.around(doc);
    // An edited file may be part of further programs, where the symbol is
    // used as well.
    let edit = loop {
        let Some(edit) = compute_rename_in(doc, &others, pos, new_name) else {
            return Ok(None);
        };
        let changed: Vec<_> = edit
            .changes
            .iter()
            .flatten()
            .map(|(u, _)| u.clone())
            .collect();
        let more = programs.around_all(doc, &changed);
        if more.len() <= others.len() {
            break edit;
        }
        others = more;
    };
    if let Some(file) = programs.unreadable(doc, &others) {
        return Err(format!(
            "{} is part of the program but cannot be read as UTF-8 text",
            file.display()
        ));
    }
    let outside = edit.changes.iter().flatten().find_map(|(uri, _)| {
        let path = uri.to_file_path().ok()?;
        (*uri != doc.uri && !path.starts_with(root?)).then_some(path)
    });
    match outside {
        Some(path) => Err(format!(
            "the symbol is also used in {}, outside the workspace",
            path.display()
        )),
        None => Ok(Some(edit)),
    }
}

/// Compute rename workspace edits.
pub fn compute_rename(doc: &Document, pos: Position, new_name: &str) -> Option<WorkspaceEdit> {
    compute_rename_in(doc, &[], pos, new_name)
}

fn compute_rename_in(
    doc: &Document,
    others: &[&Document],
    pos: Position,
    new_name: &str,
) -> Option<WorkspaceEdit> {
    // `move.w Foo,d1` must not turn into `move.w d0,d1`.
    let lower = new_name.to_ascii_lowercase();
    if !is_valid_ident(new_name)
        || is_register(&lower)
        || is_mnemonic(&lower)
        || lookup_directive(&lower).is_some()
    {
        return None;
    }
    // Between local and global, the scope of the labels around it changes.
    let old = doc.get_word_at_position(pos)?.word;
    if is_local_label(&old) != is_local_label(new_name) {
        return None;
    }

    // Verify renameable
    let _ = prepare_rename_in(doc, others, pos)?;
    // A name already defined where the symbol lives would merge the two.
    let line = pos.line as usize;
    if is_defined(doc, others, new_name, line) {
        return None;
    }

    let references = references_in(doc, others, pos, true);
    if references.is_empty() {
        return None;
    }

    let mut changes: HashMap<_, Vec<TextEdit>> = HashMap::new();
    for loc in references {
        changes.entry(loc.uri).or_default().push(TextEdit {
            range: loc.range,
            new_text: new_name.to_string(),
        });
    }

    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::Url;

    #[test]
    fn test_compute_rename() {
        let uri = Url::parse("file:///test.s").unwrap();
        let src = "OldName:\n    bra OldName\n";
        let doc = Document::new(uri.clone(), 1, src.to_string());

        let edit = compute_rename(
            &doc,
            Position {
                line: 0,
                character: 2,
            },
            "NewName",
        )
        .expect("rename should succeed");

        let edits = &edit.changes.unwrap()[&uri];
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].new_text, "NewName");
        assert_eq!(edits[1].new_text, "NewName");
    }

    fn renamed(src: &str, line: u32, character: u32, new_name: &str) -> String {
        let uri = Url::parse("file:///test.s").unwrap();
        let doc = Document::new(uri.clone(), 1, src.to_string());
        let edit = compute_rename(&doc, Position { line, character }, new_name).expect(src);
        let mut lines: Vec<String> = src.lines().map(String::from).collect();
        let mut edits = edit.changes.unwrap().remove(&uri).unwrap();
        edits.sort_by_key(|e| std::cmp::Reverse(e.range.start));
        for e in edits {
            let (from, to) = (e.range.start.character, e.range.end.character);
            lines[e.range.start.line as usize]
                .replace_range(from as usize..to as usize, &e.new_text);
        }
        lines.join("\n")
    }

    #[test]
    fn local_labels_keep_their_scope_across_constants_and_macros() {
        let src = "A:\n.l: nop\nX equ 5\nm macro\nin: nop\n endm\n bra .l\nB: bra A.l";
        assert_eq!(renamed(src, 1, 1, ".n"), src.replace(".l", ".n"));
        assert_eq!(
            renamed(src, 0, 0, "Main"),
            src.replace("A:", "Main:").replace("A.l", "Main.l")
        );
    }

    #[test]
    fn macros_are_renamed_in_any_case_and_after_labels() {
        let src = "Foo macro\n nop\n endm\n foo\ny FOO";
        assert_eq!(
            renamed(src, 3, 2, "Bar"),
            "Bar macro\n nop\n endm\n Bar\ny Bar"
        );
    }
}
