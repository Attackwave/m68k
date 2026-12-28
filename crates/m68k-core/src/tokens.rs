//! Line splitting and name classification for m68k assembler source.

use std::collections::HashMap;

/// Byte offset of a `*` that starts a comment, if the line has one.
///
/// Motorola syntax overloads `*` three ways: comment marker, multiply
/// operator, and "current PC". They are told apart by position:
///
/// * column 1 — always a comment (`* header banner`);
/// * preceded by whitespace *and* followed by whitespace, or by a word
///   that can't continue an expression — a trailing comment
///   (`FOO EQU 0    * for assembler's sake`);
/// * anywhere else — the operator or the PC symbol (`WIDTH*HEIGHT`,
///   `BRA *`, `DC.L *+4`).
///
/// Quoted text is skipped so a `*` inside a string stays literal.
fn find_star_comment(line: &str) -> Option<usize> {
    if line.starts_with('*') {
        return Some(0);
    }

    // Iterate by character, tracking the preceding one: a byte-indexed
    // walk would slice mid-codepoint on non-ASCII input, which real
    // sources do contain (comments and string literals in Latin-1 or
    // UTF-8) and which a fuzzer finds immediately.
    let mut in_quote = false;
    let mut quote_char = '\0';
    let mut prev: Option<char> = None;
    for (i, ch) in line.char_indices() {
        if in_quote {
            if ch == quote_char {
                in_quote = false;
            }
            prev = Some(ch);
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_quote = true;
            quote_char = ch;
            prev = Some(ch);
            continue;
        }
        if ch != '*' || i == 0 {
            prev = Some(ch);
            continue;
        }
        // Must follow whitespace: `A*2` is a multiply.
        if !prev.is_some_and(|p| p.is_whitespace()) {
            prev = Some(ch);
            continue;
        }
        // Whitespace *before* the star is necessary but not sufficient —
        // `A * 2` is still a multiply. What follows decides:
        //
        //   * a letter or `[`/`_` starts prose — a comment
        //     (`MACRO   * [baseOffset]`, `EQU 0  * for assembler's sake`);
        //   * a digit, `$`, `(`, `%` or an operator continues the
        //     expression (`A * 2`, `SIZE * $10`), unless the text after
        //     it shows prose (see `number_starts_prose`) or the `*` starts
        //     a comment column (see `in_comment_column`);
        //   * a quote that never closes is a ditto mark (`*    "`);
        //   * end of line is the PC symbol (`BRA *`).
        //
        // `[` matters specifically because the Amiga headers document
        // optional macro parameters as `* [baseOffset]`; treating that as
        // a parameter list left `\1` unsubstituted in the macro body.
        // `*` is one byte, so `i + len_utf8()` is a valid boundary.
        let rest = line[i + ch.len_utf8()..].trim_start();
        match rest.chars().next() {
            Some(c) if c.is_alphabetic() || c == '[' || c == '_' => return Some(i),
            Some(c @ ('"' | '\'')) if !rest[1..].contains(c) => return Some(i),
            // Set off in a column of its own (`ONE_DOT equ $2<tab>* 1<<1`):
            // an operator has the same space on both sides.
            Some(_) if in_comment_column(&line[..i], &line[i + 1..]) => return Some(i),
            Some(c) if c.is_ascii_digit() && number_starts_prose(rest, &line[..i]) => {
                return Some(i);
            }
            _ => {
                prev = Some(ch);
                continue;
            }
        }
    }
    None
}

/// Whether a `*` between `before` and `after` stands in a comment column: a
/// tab or at least three spaces before it, but one space after it. The value
/// before it must be complete, or the `*` is the location counter.
fn in_comment_column(before: &str, after: &str) -> bool {
    let value = before.trim_end();
    let gap = &before[value.len()..];
    let operand_field = value.split_whitespace().count() > 2;
    operand_field
        && value.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ')' | '"' | '\''))
        && (gap.contains('\t') || gap.len() >= 3)
        && after.starts_with(' ')
        && !after[1..].starts_with(char::is_whitespace)
}

/// Whether `rest`, the text after a ` * `, is prose although it starts with
/// a digit. The Amiga headers have both shapes this tells from `A * 2`:
///
/// * a word directly after the number (`EQU $000F  * 4 bit mask`): no
///   expression has two terms in a row;
/// * a legend (`WORD ci_OpCode  * 0 = move, 1 = wait`), but only in a macro
///   call: `IF A * 2 = B` compares.
fn number_starts_prose(rest: &str, before: &str) -> bool {
    let Some((_, after)) = rest.split_once(char::is_whitespace) else {
        return false;
    };
    let after = after.trim_start();
    match after.chars().next() {
        Some(c) if c.is_alphanumeric() => true,
        Some('=') if !after.starts_with("==") => !before.split_whitespace().take(2).any(|word| {
            let name = word.split('.').next().unwrap_or(word).to_lowercase();
            is_mnemonic(&name) || is_directive(&name) || name.starts_with("if")
        }),
        _ => false,
    }
}

/// Byte offset of the comment that ends `line`, its `;` or `*` included.
pub fn comment_start(line: &str) -> Option<usize> {
    let mut quote = None;
    // `char_indices()` gives byte offsets, which slicing needs: a character
    // count would cut a line with non-ASCII text in the wrong place.
    let semicolon = line.char_indices().find_map(|(i, ch)| {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == ';' => return Some(i),
            None => {}
        }
        None
    });
    // `*` also starts a comment in Motorola syntax, but only where an
    // operand can't continue: at the start of the line, or after
    // whitespace that follows a complete operand field. The Amiga system
    // headers rely on this — `FOO EQU 0    * for assembler's sake`.
    //
    // Crucially it must stay a multiply operator when it appears *inside*
    // an expression (`SIZE EQU WIDTH*HEIGHT`), and `*` alone is also the
    // "current PC" symbol, so only a `*` preceded by whitespace and
    // followed by something other than an operand character is treated as
    // a comment.
    find_star_comment(&line[..semicolon.unwrap_or(line.len())]).or(semicolon)
}

/// Split a source line into (label, mnemonic, size, operand_texts).
///
/// Empty operands are dropped; [`split_line_positional`] keeps them.
pub fn split_line(line: &str) -> (Option<String>, String, String, Vec<String>) {
    split_line_as(line, Operands::NonEmpty)
}

/// [`split_line`] for a macro invocation: every comma separates a position,
/// so an empty operand is kept as an empty string, and an operand written
/// `<...>` is one operand whatever it contains (returned with its brackets,
/// see [`macro_argument`]).
pub fn split_line_positional(line: &str) -> (Option<String>, String, String, Vec<String>) {
    split_line_as(line, Operands::Positional)
}

/// The text a macro argument substitutes: `<...>` only groups, so the
/// brackets are not part of it.
pub fn macro_argument(operand: &str) -> &str {
    match operand.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
        Some(inner) if Groups::find(operand).end(0) == Some(operand.len()) => inner.trim(),
        _ => operand,
    }
}

/// How the operand field is split.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operands {
    /// Empty operands are dropped.
    NonEmpty,
    /// Empty operands are kept and `<...>` groups.
    Positional,
}

fn split_line_as(line: &str, mode: Operands) -> (Option<String>, String, String, Vec<String>) {
    let mut line = line.to_string();

    if let Some(pos) = comment_start(&line) {
        line.truncate(pos);
    }

    // Whether the source line began flush left, before trimming — used
    // below to tell a bare label in column 1 from an indented mnemonic.
    let starts_in_column_1 = line.chars().next().is_some_and(|c| !c.is_whitespace());

    let line = line.trim();
    if line.is_empty() {
        return (None, String::new(), String::new(), vec![]);
    }

    // `NAME = expr` is the assignment spelling of EQU, and the one the
    // Amiga system headers and most tutorial sources actually use
    // (`ExecBase = 4`). Normalising it here means the whole existing EQU
    // path applies unchanged.
    //
    // The `=` must be the *first* one and must not be part of a comparison
    // operator (`<=`, `>=`, `==`, `!=`), which appear in `IF` conditions;
    // and the left side must be a plain identifier, so `move.l #1,d0` and
    // an indented `= 4` continuation are both left alone.
    if let Some(eq) = line.find('=')
        && eq > 0
        && !matches!(line.as_bytes()[eq - 1], b'<' | b'>' | b'!' | b'=')
        && line.as_bytes().get(eq + 1) != Some(&b'=')
    {
        let name = line[..eq].trim();
        let value = line[eq + 1..].trim();
        if !name.is_empty() && !value.is_empty() && is_valid_ident(name) {
            return (
                Some(name.to_string()),
                "equ".to_string(),
                String::new(),
                split_operands(value, mode),
            );
        }
    }

    // Check for label: colon form
    let mut result: Option<(Option<String>, String, String, Vec<String>)> = None;
    if let Some(colon_pos) = line.find(':') {
        let potential_label = &line[..colon_pos];
        if is_valid_ident(potential_label.trim()) {
            let label = Some(potential_label.trim().to_string());
            let rest = line[colon_pos + 1..].trim();
            result = Some(if rest.is_empty() {
                (label, String::new(), String::new(), vec![])
            } else {
                let (_, m, s, o) = parse_rest(rest, mode);
                (label, m, s, o)
            });
        }
    }
    if let Some(r) = result {
        return r;
    }

    // Check for label without colon (IDENT followed by directive)
    //
    // The first word must not itself be an instruction: several directive
    // names are also ordinary label names, so `BEQ END` would otherwise be
    // read as "label BEQ, directive END" and silently *end the assembly* at
    // a forward branch to a label called `end` — no error, just a truncated
    // program. A mnemonic is never a label, which settles it.
    let parts: Vec<&str> = line.splitn(2, char::is_whitespace).collect();
    if parts.len() == 2
        && is_valid_ident(parts[0])
        && !takes_cache_scope_operand(parts[0])
        // A size suffix is part of the instruction token, not of a label.
        // Otherwise `BPL.S fail` looks like label `BPL.S` followed by the
        // FAIL directive, while `BPL fail` parses correctly. The same
        // holds for a sized directive: `DC.L error` is data naming a
        // label, not label `DC.L` followed by the ERROR directive.
        && !is_mnemonic(parts[0].split('.').next().unwrap_or(parts[0]))
        && !(parts[0].contains('.')
            && is_directive(&parts[0].split('.').next().unwrap_or("").to_lowercase()))
    {
        let rest = parts[1].trim();
        let rest_parts: Vec<&str> = rest.splitn(2, char::is_whitespace).collect();
        if let Some(first) = rest_parts.first() {
            let mnem = first.split('.').next().unwrap_or(first).to_lowercase();
            // `REG` needs a label but is also a plausible symbol name, and
            // the reference assembler accepts it as one. It is only a
            // directive when a register list follows, which tells
            // `SAVE REG D0-D3` (label + directive) apart from `BEQ REG`
            // (branch to a label called REG).
            let is_reg_directive = mnem == "reg" && rest_parts.len() == 2;
            // `WORDSUM` is as plausible a symbol: a macro call naming one is
            // indented, a label is not.
            let is_wordsum = mnem == "wordsum" && starts_in_column_1;
            // An indented first word is a label only where the directive has
            // an operand (or defines a macro). `call end` is a macro call
            // that names a label; as a directive it would cut off the rest
            // of the source without a word.
            let has_operand = rest_parts
                .get(1)
                .is_some_and(|rest| !rest.trim_start().starts_with(','));
            let is_directive =
                is_directive(&mnem) && (starts_in_column_1 || has_operand || mnem == "macro");
            if is_directive || is_reg_directive || is_wordsum {
                return parse_rest_with_label(rest, Some(parts[0].to_string()), mode);
            }
        }
    }

    // A label alone on its line, without a colon — `.exit` or `START`
    // written in column 1. Motorola assemblers treat a bare identifier
    // starting in column 1 as a label definition, colon or not.
    //
    // The column-1 test is what keeps this from swallowing operand-less
    // mnemonics: `RTS` and `NOP` are written indented, so they still parse
    // as instructions and an indented typo is still reported as an unknown
    // mnemonic rather than silently becoming a label.
    if starts_in_column_1 && parts.len() == 1 && is_valid_ident(line) {
        return (Some(line.to_string()), String::new(), String::new(), vec![]);
    }

    // Label in column 1 followed by an *instruction* on the same line —
    // `.loop  move.l $dff004,d0`, the ordinary Amiga loop idiom. The
    // colon-less branch above only fires when a *directive* follows, so
    // this shape fell through to `parse_rest`, which read the label as the
    // mnemonic and reported the instruction as an unparsable operand.
    //
    // Column 1 is again what makes it safe: an indented `move.l ...` still
    // parses as the instruction it is, because a mnemonic is never written
    // flush left.
    if starts_in_column_1
        && parts.len() == 2
        && is_valid_ident(parts[0])
        && !takes_cache_scope_operand(parts[0])
    {
        let rest = parts[1].trim();
        let mnem_full = rest.split(char::is_whitespace).next().unwrap_or(rest);
        let mnem = mnem_full
            .split('.')
            .next()
            .unwrap_or(mnem_full)
            .to_lowercase();
        if is_mnemonic(&mnem) || is_coprocessor_mnemonic(&mnem) {
            return parse_rest_with_label(rest, Some(parts[0].to_string()), mode);
        }
    }

    parse_rest(line, mode)
}

fn parse_rest_with_label(
    rest: &str,
    label: Option<String>,
    mode: Operands,
) -> (Option<String>, String, String, Vec<String>) {
    let (label2, mnemonic, size, operands) = parse_rest(rest, mode);
    let label = label.or(label2);
    (label, mnemonic, size, operands)
}

fn parse_rest(rest: &str, mode: Operands) -> (Option<String>, String, String, Vec<String>) {
    if rest.is_empty() {
        return (None, String::new(), String::new(), vec![]);
    }

    let parts: Vec<&str> = rest.splitn(2, char::is_whitespace).collect();
    let mnemonic_full = parts[0];
    let operand_str = if parts.len() > 1 { parts[1].trim() } else { "" };

    let (mnemonic, size) = if let Some(dot_pos) = mnemonic_full.find('.') {
        (
            mnemonic_full[..dot_pos].to_lowercase(),
            mnemonic_full[dot_pos + 1..].to_lowercase(),
        )
    } else {
        (mnemonic_full.to_lowercase(), String::new())
    };

    let operands = if operand_str.is_empty() {
        vec![]
    } else {
        split_operands(operand_str, mode)
    };

    (None, mnemonic, size, operands)
}

/// The `<...>` groups of an operand field: the end (after the `>`) by the
/// position of the `<`.
///
/// A group starts where an operand does and ends at the matching `>` outside
/// quotes that ends an operand, so a `>` inside an expression does not close
/// it. Groups nest (`<<a,b>,c>`). ` <x` after a word opens one too, as in a
/// macro call passed as an argument (`<inner <a,b>,c>`), but only if the
/// brackets then balance: otherwise it was a comparison (`<1 <2,3>`).
struct Groups {
    after_word: HashMap<usize, usize>,
    operand_start: HashMap<usize, usize>,
}

impl Groups {
    fn find(text: &str) -> Self {
        Self {
            after_word: match_groups(text, true),
            operand_start: match_groups(text, false),
        }
    }

    fn end(&self, start: usize) -> Option<usize> {
        self.after_word
            .get(&start)
            .or_else(|| self.operand_start.get(&start))
            .copied()
    }
}

/// One pass over `text` for [`Groups`], with or without groups opening after
/// a word.
fn match_groups(text: &str, after_word: bool) -> HashMap<usize, usize> {
    let mut ends = HashMap::new();
    if !text.contains('<') {
        return ends;
    }
    let mut open = Vec::new();
    let mut quote = None;
    let mut at_operand_start = true;
    let mut after_space = false;
    for (i, ch) in text.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            after_space = false;
            continue;
        }
        let rest = &text[i + ch.len_utf8()..];
        let opens = ch == '<'
            && (at_operand_start
                || (after_word
                    && after_space
                    && rest.starts_with(|c: char| {
                        !c.is_whitespace() && !matches!(c, '<' | '=' | '>')
                    })));
        after_space = ch.is_whitespace();
        if !after_space {
            at_operand_start = opens || ch == ',';
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if opens {
            open.push(i);
        } else if ch == '>' {
            let rest = rest.trim_start();
            if (rest.is_empty()
                || rest.starts_with(',')
                || (open.len() > 1 && rest.starts_with('>')))
                && let Some(start) = open.pop()
            {
                ends.insert(start, i + 1);
            }
        }
    }
    ends
}

fn split_operands(text: &str, mode: Operands) -> Vec<String> {
    let mut operands = Vec::new();
    let mut depth = 0;
    let mut current = String::new();
    let mut in_quote = false;
    let mut quote_char = ' ';

    let groups = (mode == Operands::Positional).then(|| Groups::find(text));
    // End of a `<...>` group already copied to `current`.
    let mut group_end = 0;

    for (i, ch) in text.char_indices() {
        if i < group_end {
            continue;
        }
        if in_quote {
            current.push(ch);
            if ch == quote_char {
                in_quote = false;
            }
            continue;
        }
        if ch == '<'
            && depth == 0
            && current.trim().is_empty()
            && let Some(end) = groups.as_ref().and_then(|g| g.end(i))
        {
            group_end = end;
            current.push_str(&text[i..group_end]);
        } else if ch == '"' || ch == '\'' {
            in_quote = true;
            quote_char = ch;
            current.push(ch);
        } else if ch == '(' || ch == '[' || ch == '{' {
            depth += 1;
            current.push(ch);
        } else if ch == ')' || ch == ']' || ch == '}' {
            depth -= 1;
            current.push(ch);
        } else if ch == ',' && depth == 0 {
            let val = current.trim().to_string();
            if !val.is_empty() || mode == Operands::Positional {
                operands.push(val);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }

    let val = current.trim().to_string();
    if !val.is_empty() || mode == Operands::Positional {
        operands.push(val);
    }

    operands
}

pub fn is_valid_ident(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // A leading '.' marks a *local* label (`.loop`), the convention used by
    // vasm, Devpac, PhxAss and ASM-One: the name is scoped to the preceding
    // global label, so the same `.loop` may appear once per subroutine.
    // Such a name must still have something after the dot.
    let body = match s.strip_prefix('.') {
        Some(rest) => {
            if rest.is_empty() {
                return false;
            }
            rest
        }
        None => s,
    };
    let mut chars = body.chars();
    let first = chars.next().unwrap();
    if !first.is_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '$')
}

/// Whether `name` is a local label (`.loop`) rather than a global one.
///
/// Callers scope these against the most recent global label; see
/// `Assembler`'s label handling.
pub fn is_local_label(name: &str) -> bool {
    name.len() > 1 && name.starts_with('.')
}

/// Whether `word` names an instruction, for telling `LABEL  mnemonic ...`
/// apart from a mnemonic that merely starts in column 1.
///
/// Driven by [`crate::opcodes::opcode_patterns`] so there is no second list
/// of instruction names to keep in sync. That table spells the conditional
/// families as placeholders (`Bcc`, `DBcc`, `Scc`, `FBcc`, …), so the
/// concrete spellings are expanded from the condition names here — `bne`
/// and `dbeq` appear nowhere in the table literally.
pub fn is_mnemonic(word: &str) -> bool {
    /// The condition codes of the integer unit, as written in source.
    const CONDITIONS: &[&str] = &[
        "t", "f", "hi", "ls", "cc", "hs", "cs", "lo", "ne", "eq", "vc", "vs", "pl", "mi", "ge",
        "lt", "gt", "le",
    ];
    /// Those of the FPU.
    const FPU_CONDITIONS: &[&str] = &[
        "f", "eq", "ogt", "oge", "olt", "ole", "ogl", "or", "un", "ueq", "ugt", "uge", "ult",
        "ule", "ne", "t", "sf", "seq", "gt", "ge", "lt", "le", "gl", "gle", "ngle", "ngl", "nle",
        "nlt", "nge", "ngt", "sne", "st",
    ];

    let w = word.to_lowercase();
    if w.is_empty() {
        return false;
    }

    if crate::opcodes::opcode_patterns()
        .iter()
        .any(|p| !p.mnemonic.contains("cc") && p.mnemonic.eq_ignore_ascii_case(&w))
    {
        return true;
    }

    // Conditional families: <prefix><cc>.
    if matches!(w.as_str(), "bra" | "bsr" | "dbra") {
        return true;
    }
    let family = |prefixes: &[&str], conditions: &[&str]| {
        prefixes
            .iter()
            .filter_map(|prefix| w.strip_prefix(prefix))
            .any(|cc| conditions.contains(&cc))
    };
    family(&["b", "db", "s", "trap"], CONDITIONS)
        || family(&["fb", "fdb", "fs", "ftrap"], FPU_CONDITIONS)
}

/// MMU, cache and FPU instructions that [`is_mnemonic`]'s table holds only
/// as a family. Kept apart from it: that one also says which words cannot be
/// labels, and these stay usable as such.
pub fn is_coprocessor_mnemonic(word: &str) -> bool {
    let w = word.to_uppercase();
    match w.as_str() {
        "FMOVE" | "FMOVEM" | "FMOVECR" | "FSINCOS" | "FSAVE" | "FRESTORE" | "FTST" | "FCMP"
        | "FNOP" | "PFLUSHN" => true,
        _ if w.starts_with('F') => {
            crate::opcodes::fpu_arith_code(&w).is_some()
                || crate::opcodes::fpu_short_code(&w).is_some()
        }
        _ => crate::cpu_gate::min_cpu_for_mnemonic(&w).is_some(),
    }
}

/// The 68040 cache instructions take a cache-scope name as their first
/// operand, one of which (`DC`) is spelled exactly like the define-constant
/// directive. Without this exclusion, `CPUSHA DC` parses as "label CPUSHA,
/// directive DC" and fails with "DC requires size and values" — the
/// label-without-colon heuristic below can't tell the two apart on its own.
fn takes_cache_scope_operand(word: &str) -> bool {
    matches!(
        word.to_lowercase().as_str(),
        "cinva" | "cpusha" | "cinvl" | "cinvp" | "cpushl" | "cpushp"
    )
}

/// Directive names recognised while *splitting* a line, so that
/// `NAME DIRECTIVE args` is understood as a label plus a directive rather
/// than as a mnemonic.
///
/// Only directives that genuinely take a label belong here. A name in this
/// list is also claimed in the *operand* position — `BEQ far` would be read
/// as the label `BEQ` followed by the directive `far` — so an entry that
/// does not need a label makes that word unusable as a symbol. The
/// reference assembler accepts `far`, `near`, `auto`, `reg` and `cpu` as
/// ordinary labels, and so must this.
///
/// Directives that stand alone (`NEAR`, `MACHINE 68020`, `INCDIR "x"`) are
/// deliberately absent; `assembler::is_directive_name` recognises them once
/// the line has been split, which is enough.
pub fn is_directive(s: &str) -> bool {
    matches!(
        s,
        "org"
            | "equ"
            // EQUR/REG are label-taking by definition: `CNT EQUR D3`.
            | "equr"
            | "dc"
            | "dcb"
            | "ds"
            | "even"
            | "align"
            | "include"
            | "incbin"
            | "macro"
            | "endm"
            | "section"
            | "set"
            | "xref"
            | "xdef"
            | "public"
            | "extern"
            | "rept"
            | "irp"
            | "irpc"
            | "endr"
            | "if"
            | "ifeq"
            | "ifne"
            | "ifgt"
            | "iflt"
            | "ifge"
            | "ifle"
            | "ifdef"
            | "ifndef"
            | "ifc"
            | "ifnc"
            | "end"
            | "fail"
            | "warning"
            | "error"
            | "rs"
            | "rsreset"
            | "rsset"
            | "opt"
            | "cnop"
            | "offset"
            | "mexit"
            | "exitm"
            | "print"
            | "printt"
            | "printv"
            | "list"
            | "nolist"
            | "page"
            | "title"
            | "noreturn"
            | "sopt"
            | "llen"
            | "plen"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_line_label_colon() {
        let result = split_line("label: nopmac");
        eprintln!("split_line('label: nopmac') = {:?}", result);
        assert_eq!(
            result.0,
            Some("label".to_string()),
            "label should be Some('label')"
        );
        assert_eq!(result.1, "nopmac", "mnemonic should be 'nopmac'");
    }

    #[test]
    fn test_split_line_label_colon_2() {
        let result = split_line("myLabel: instruction arg1,arg2");
        eprintln!(
            "split_line('myLabel: instruction arg1,arg2') = {:?}",
            result
        );
        assert_eq!(result.0, Some("myLabel".to_string()));
        assert_eq!(result.1, "instruction");
    }

    #[test]
    fn sized_branch_to_directive_named_label_is_an_instruction() {
        for (instruction, expected_mnemonic, expected_size, expected_target) in [
            ("BPL.S fail", "bpl", "s", "fail"),
            ("BNE.S FAIL", "bne", "s", "FAIL"),
            ("BRA.S fail", "bra", "s", "fail"),
            ("BRA.W end", "bra", "w", "end"),
            ("DC.L error", "dc", "l", "error"),
        ] {
            let (label, mnemonic, size, operands) = split_line(instruction);
            assert_eq!(label, None, "{instruction}");
            assert_eq!(mnemonic, expected_mnemonic, "{instruction}");
            assert_eq!(size, expected_size, "{instruction}");
            assert_eq!(operands, [expected_target], "{instruction}");
        }
    }

    #[test]
    fn test_split_line_multibyte_utf8_before_comment_does_not_panic() {
        // Fuzzing regression: the comment-stripping loop used to pair a
        // `chars().enumerate()` *character* index with a byte-indexed
        // `line[..pos]` slice. Any multi-byte UTF-8 character before a `;`
        // made the character index diverge from the byte offset, slicing
        // mid-codepoint and panicking ("byte index is not a char
        // boundary"). `\u{fffd}` (replacement character, 3 bytes) is what
        // `String::from_utf8_lossy` produces for invalid input, which is
        // how the fuzz harness (assembler_pipeline) reached this.
        let result = split_line("\u{fffd} ; comment");
        assert_eq!(result.1, "\u{fffd}");
    }
}
