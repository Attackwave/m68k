//! Expansion of `INCLUDE`, macros and REPT/IRP/IRPC into the plain text the
//! two passes read.
//!
//! The source is walked once, in the order it takes effect: a macro body, a
//! repeated block or an included file is read in place, before the line
//! after it. Conditionals are evaluated on the way as far as the constants
//! defined so far decide them, so a macro, a constant or an `INCLUDE` in a
//! branch not taken does not count. A condition that needs an address stays
//! open; both its branches are expanded, and pass 1, which evaluates every
//! conditional again, picks one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use m68k_core::errors::AsmError;
use m68k_core::tokens::{
    is_mnemonic, is_valid_ident, macro_argument, split_line, split_line_positional,
};

use crate::assembler::{
    Assembler, MacroDefinition, SourceOrigin, SymbolTable, conditional_holds, here,
    is_directive_name, numeric_condition, replace_word, spend_expansion,
};
use crate::directives::{
    evaluate_constant, read_source_file, resolve_include_path_in, strip_quotes,
};

const MAX_INCLUDE_DEPTH: usize = 64;
const MAX_MACRO_DEPTH: usize = 1000;

/// A source line and where it was written.
#[derive(Debug, Clone)]
struct Line {
    text: String,
    origin: SourceOrigin,
    /// The file (by number) and line it was written in. Unlike `origin`,
    /// not the call for a line of a macro body.
    written: (usize, usize),
}

/// What a [`Frame`] reads its lines for.
#[derive(Debug, PartialEq)]
enum Kind {
    /// The source or an included file, with the include directory to go
    /// back to afterwards.
    File {
        path: PathBuf,
        back: PathBuf,
    },
    /// A macro call, with the number of conditionals open around it and the
    /// include directory to go back to.
    Macro {
        conditionals: usize,
        back: PathBuf,
    },
    Repeat,
}

/// A text being read. Frames stack up; the innermost supplies the next line.
struct Frame {
    kind: Kind,
    lines: Rc<Vec<Line>>,
    next: usize,
    /// How often to start over at the end.
    again: usize,
}

/// An open conditional: whether its current branch is taken, if known.
#[derive(Debug, Clone, Copy)]
struct Open(Option<bool>);

/// Whether a line below `open` is assembled: `None` while not known.
fn taken(open: &[Open]) -> Option<bool> {
    let mut all = Some(true);
    for frame in open {
        match frame.0 {
            Some(false) => return Some(false),
            Some(true) => {}
            None => all = None,
        }
    }
    all
}

/// State of one expansion.
#[derive(Default)]
struct Expansion {
    frames: Vec<Frame>,
    open: Vec<Open>,
    /// Constants with a value known here.
    consts: SymbolTable,
    /// Every name defined so far; `false` if only under an open condition,
    /// or as something that is not in the symbol table.
    defined: HashMap<String, bool>,
    /// Files read so far, with the line whose `INCLUDE` read them; `None` if
    /// only under an open condition.
    included: HashMap<PathBuf, Option<(usize, usize)>>,
    /// The `RS` counter, if known.
    rs: Option<i64>,
    /// Results of the conditionals decided here, by 1-based output line.
    decided: HashMap<usize, bool>,
    files: usize,
    output: Vec<String>,
    origins: Vec<SourceOrigin>,
    /// Errors with the 0-based output line they belong to.
    errors: Vec<(String, usize)>,
    exhausted: bool,
}

impl Expansion {
    fn emit(&mut self, text: String, origin: SourceOrigin) {
        self.output.push(text);
        self.origins.push(origin);
    }

    fn error(&mut self, message: String, origin: &SourceOrigin) {
        // A comment, not an empty line: `str::lines` drops an empty last
        // line, and the error with it.
        self.emit(";".into(), origin.clone());
        self.errors.push((message, self.output.len() - 1));
    }

    /// The value of a constant expression, unless it needs an address or a
    /// symbol not known here.
    fn value(&self, expr: &str) -> Option<i64> {
        evaluate_constant(expr, &self.consts, |name| self.is_defined(name))
    }

    /// Whether a symbol is defined so far, if known. A local label is stored
    /// under its scope, a local constant is not.
    fn is_defined(&self, name: &str) -> Option<bool> {
        let entry = self
            .defined
            .get(&self.consts.resolve_name(name))
            .or_else(|| self.defined.get(name));
        match entry {
            Some(true) => Some(true),
            Some(false) => None,
            None => Some(false),
        }
    }

    /// Whether a conditional holds, if the text so far decides it.
    fn decide(&self, name: &str, args: &[String]) -> Option<bool> {
        match name {
            "ifc" | "ifnc" => conditional_holds(name, args, &self.consts, 0).ok(),
            "ifdef" | "ifndef" | "ifd" | "ifnd" => {
                let known = self.is_defined(args.first().map_or("", |a| a.trim()))?;
                Some(known == matches!(name, "ifdef" | "ifd"))
            }
            _ => numeric_condition(name, self.value(args.first()?)?).ok(),
        }
    }

    /// A label on `ELSE` or `ENDC` still belongs to the branch above.
    fn note_branch_label(&mut self, label: &Option<String>) {
        if let Some(label) = label
            && taken(&self.open) != Some(false)
        {
            self.note_definition(label, "", "", &[]);
        }
    }

    /// Follow the `RS` counter through a line that is passed on, and define
    /// the label of an `RS`.
    fn note_rs(&mut self, label: Option<&str>, mnemonic: &str, size: &str, operands: &[String]) {
        let certain = taken(&self.open) == Some(true);
        let next = match mnemonic {
            "rsreset" => Some(0),
            "rsset" => match operands.first() {
                Some(value) => self.value(value),
                None => self.rs,
            },
            "rs" => {
                if let Some(label) = label {
                    self.define(label, self.rs);
                }
                let element = match size {
                    "b" => 1,
                    "l" => 4,
                    _ => 2,
                };
                let count = match operands.first() {
                    Some(count) => self.value(count),
                    None => Some(1),
                };
                let field = count.and_then(|n| n.checked_mul(element));
                self.rs.zip(field).and_then(|(rs, n)| rs.checked_add(n))
            }
            _ => return,
        };
        self.rs = next.filter(|n| certain && u32::try_from(*n).is_ok());
    }

    /// Define a constant, under its name as written.
    fn define(&mut self, name: &str, value: Option<i64>) {
        let certain = taken(&self.open) == Some(true);
        match value {
            Some(value) if certain => self.consts.set_constant(name, value, None),
            _ => self.consts.remove(name),
        }
        let was = self.defined.get(name) == Some(&true);
        self.defined.insert(name.to_string(), certain || was);
    }

    /// Record what a line that is passed on defines.
    fn note_definition(&mut self, label: &str, mnemonic: &str, size: &str, operands: &[String]) {
        let certain = taken(&self.open) == Some(true);
        match mnemonic {
            "equ" | "set" => {
                let value = self.value(&operands.join(",")).filter(|_| size.is_empty());
                self.define(label, value);
            }
            // Register names are not in the symbol table; `note_rs` defines
            // the fields of a structure.
            "equr" | "reg" | "rs" => {}
            _ => {
                if !label.starts_with('.') && certain {
                    self.consts.set_local_scope(Some(label.to_string()));
                }
                let name = self.consts.resolve_name(label);
                let was = self.defined.get(&name) == Some(&true);
                self.defined.insert(name, certain || was);
            }
        }
    }
}

/// Replace `\name` in `text`. The longest name that fits counts, and what is
/// put in is not searched again.
fn substitute(text: &str, names: &[(String, String)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let fitting = names
            .iter()
            .filter(|(name, _)| !name.is_empty() && rest.starts_with(name.as_str()))
            .max_by_key(|(name, _)| name.len());
        match fitting {
            Some((name, value)) => {
                out.push_str(value);
                rest = &rest[name.len()..];
            }
            None => out.push('\\'),
        }
    }
    out.push_str(rest);
    out
}

fn file_lines(text: &str, file: Option<&str>, number: usize) -> Rc<Vec<Line>> {
    let line = |(idx, text): (usize, &str)| Line {
        text: text.to_string(),
        origin: SourceOrigin {
            file: file.map(str::to_string),
            line: idx + 1,
            macro_name: None,
        },
        written: (number, idx + 1),
    };
    Rc::new(text.lines().enumerate().map(line).collect())
}

/// Where the colon is missing in `name call args`, written in column 1: only
/// `is_macro`, asked with names in lower case, tells that `call` is a macro
/// and `name` therefore a label.
pub fn label_before_call(text: &str, is_macro: impl Fn(&str) -> bool) -> Option<usize> {
    if text.starts_with(char::is_whitespace) {
        return None;
    }
    let (label, mnemonic, ..) = split_line(text);
    let mut words = text.split_whitespace();
    let name = words.next().filter(|word| is_valid_ident(word))?;
    let call = words.next()?.split('.').next()?.to_lowercase();
    let is_label = label.is_none()
        && !mnemonic.is_empty()
        && !is_macro(&mnemonic)
        && !is_directive_name(&mnemonic)
        && !is_mnemonic(&mnemonic)
        && is_macro(&call);
    is_label.then_some(name.len())
}

impl Assembler {
    /// Expand `source` completely. Errors that belong to a line go to
    /// [`Self::errors`]; an include that cannot be read is returned.
    pub(crate) fn expand_source(&mut self, source: &str) -> Result<String, AsmError> {
        self.macro_definitions.clear();
        self.macro_unique_counter = 0;
        self.expansion_used = (0, 0);
        self.dependencies.clear();
        self.source_map.clear();
        let root = self.source_root.clone();
        let mut x = Expansion {
            rs: Some(0),
            ..Expansion::default()
        };
        for (name, entry) in self.symbols.iter().filter(|(_, e)| e.defined) {
            x.consts.set_constant(name, entry.exact, None);
            x.defined.insert(name.clone(), true);
        }
        x.frames.push(Frame {
            kind: Kind::File {
                path: PathBuf::new(),
                back: root.clone(),
            },
            lines: file_lines(source, None, 0),
            next: 0,
            again: 0,
        });
        let result = self.expand_lines(&mut x);
        self.source_root = root;
        result?;
        self.source_map = x.origins;
        self.expanded_conditionals = x.decided;
        for (message, line) in x.errors {
            self.errors.error(message, Some(line + 1));
        }
        Ok(x.output.join("\n"))
    }

    fn expand_lines(&mut self, x: &mut Expansion) -> Result<(), AsmError> {
        while let Some(Line {
            mut text, origin, ..
        }) = self.next_line(x, false)?
        {
            if x.exhausted {
                break;
            }
            let (mut label, mut mnemonic, mut size, mut operands) = split_line(&text);
            let is_macro = |name: &str| self.macro_definitions.contains_key(name);
            if let Some(end) = label_before_call(&text, is_macro) {
                text.insert(end, ':');
                (label, mnemonic, size, operands) = split_line(&text);
            }

            // Conditionals go to pass 1 as well, which reports their errors.
            match mnemonic.as_str() {
                "if" | "ifeq" | "ifne" | "ifgt" | "iflt" | "ifge" | "ifle" | "ifdef" | "ifndef"
                | "ifd" | "ifnd" | "ifc" | "ifnc" => {
                    let holds = match taken(&x.open) {
                        Some(false) => Some(false),
                        _ => {
                            if let Some(label) = &label {
                                x.note_definition(label, "", "", &[]);
                            }
                            x.decide(&mnemonic, &operands)
                        }
                    };
                    let decided = holds.filter(|_| taken(&x.open) == Some(true));
                    x.open.push(Open(holds));
                    x.emit(text, origin);
                    if let Some(holds) = decided {
                        x.decided.insert(x.output.len(), holds);
                    }
                    continue;
                }
                "else" => {
                    x.note_branch_label(&label);
                    if let Some(open) = x.open.last_mut() {
                        open.0 = open.0.map(|taken| !taken);
                    }
                    x.emit(text, origin);
                    continue;
                }
                "endc" | "endif" => {
                    x.note_branch_label(&label);
                    x.open.pop();
                    x.emit(text, origin);
                    continue;
                }
                _ => {}
            }
            let taken_here = taken(&x.open);

            if mnemonic == "macro"
                && let Some(name) = label
            {
                let body = self.block(x, "endm", &format!("MACRO {name}"), &origin)?;
                if let Some(body) = body
                    && taken_here != Some(false)
                {
                    self.define_macro(x, name, operands, body, taken_here, &origin);
                }
                continue;
            }
            // Pass 1 skips this line; nothing on it takes effect.
            if taken_here == Some(false) {
                x.emit(text, origin);
                continue;
            }

            match mnemonic.as_str() {
                // A terminator that no MACRO/REPT/IRP/IRPC consumed closes
                // nothing: most likely its opening line is misspelt.
                "endm" | "endr" => {
                    let what = mnemonic.to_uppercase();
                    x.error(format!("{what} without MACRO or REPT"), &origin);
                    continue;
                }
                "end" => {
                    if taken_here.is_none() {
                        x.error(
                            "END under a condition that needs an address, \
                             which is not known when the source is expanded"
                                .into(),
                            &origin,
                        );
                    }
                    self.emit_label(x, label, &origin);
                    // The ENDCs of open conditionals lie in the part not read.
                    for _ in 0..x.open.len() {
                        x.emit(" endc".into(), origin.clone());
                    }
                    break;
                }
                "mexit" | "exitm" => {
                    self.emit_label(x, label.take(), &origin);
                    if self.leave_macro(x, &origin) {
                        continue;
                    }
                }
                "rept" if !operands.is_empty() => {
                    self.expand_repeat(x, label, &operands[0], &origin)?;
                    continue;
                }
                "irp" | "irpc" if operands.len() >= 2 => {
                    let values: Vec<String> = if mnemonic == "irp" {
                        operands[1..].to_vec()
                    } else {
                        operands[1].chars().map(String::from).collect()
                    };
                    self.expand_list(x, label, &mnemonic, &operands[0], &values, &origin)?;
                    continue;
                }
                _ => {}
            }

            if !is_directive_name(&mnemonic)
                && let Some(def) = self.macro_definitions.get(&mnemonic).cloned()
            {
                self.expand_call(x, &def, label, &text, &size, &origin);
                continue;
            }

            if let Some(label) = &label {
                x.note_definition(label, &mnemonic, &size, &operands);
            }
            x.note_rs(label.as_deref(), &mnemonic, &size, &operands);
            x.emit(text, origin);
        }
        Ok(())
    }

    /// The next line, reading included files in place of their `INCLUDE`.
    /// `in_block` says the line goes into a macro or repeated block, whose
    /// includes are read when the block is expanded.
    fn next_line(&mut self, x: &mut Expansion, in_block: bool) -> Result<Option<Line>, AsmError> {
        loop {
            let Some(frame) = x.frames.last_mut() else {
                return Ok(None);
            };
            let Some(line) = frame.lines.get(frame.next) else {
                if frame.again > 0 && !frame.lines.is_empty() {
                    frame.again -= 1;
                    frame.next = 0;
                    let bytes = frame.lines.iter().map(|l| l.text.len() + 1).sum();
                    let (lines, origin) = (frame.lines.len(), frame.lines[0].origin.clone());
                    self.spend(x, lines, bytes, &origin);
                    if x.exhausted {
                        return Ok(None);
                    }
                    continue;
                }
                self.close_frame(x);
                continue;
            };
            frame.next += 1;
            let line = line.clone();
            if in_block {
                return Ok(Some(line));
            }
            let (label, mnemonic, size, operands) = split_line(&line.text);
            if !matches!(mnemonic.as_str(), "include" | "incdir") {
                return Ok(Some(line));
            }
            let taken = taken(&x.open);
            if taken == Some(false) {
                return Ok(Some(Line {
                    text: String::new(),
                    ..line
                }));
            }
            // `INCLUDE.x`: the size is part of an unquoted name.
            let name = [&size].into_iter().chain(&operands).find(|a| !a.is_empty());
            let name = name.map(|a| strip_quotes(a.trim()).to_string());
            if mnemonic == "incdir" {
                // The line itself stays, as a no-op, for the listing.
                if let Some(dir) = name {
                    let path = self.source_root.join(dir);
                    if !self.include_paths.contains(&path) {
                        self.include_paths.push(path);
                    }
                }
                return Ok(Some(line));
            }
            self.emit_label(x, label, &line.origin);
            self.open_include(x, name, &line)?;
        }
    }

    fn close_frame(&mut self, x: &mut Expansion) {
        if let Some(Frame {
            kind: Kind::File { back, .. } | Kind::Macro { back, .. },
            ..
        }) = x.frames.pop()
        {
            self.source_root = back;
        }
    }

    /// Start reading an included file.
    ///
    /// A file is read by the first `INCLUDE` that names it only, unless that
    /// was under a condition not decided here: headers often have no guard,
    /// and a second copy of their `EQU`s would collide. An `INCLUDE` in a
    /// macro or repeated block reads its file again each time.
    fn open_include(
        &mut self,
        x: &mut Expansion,
        name: Option<String>,
        line: &Line,
    ) -> Result<(), AsmError> {
        let origin = &line.origin;
        // There is no expanded line to locate these errors by, so they name
        // file and line themselves.
        let fail = |message: String| here(message, &origin.file, origin.line);
        let name = name.ok_or_else(|| fail("INCLUDE requires a filename".into()))?;
        let find = |root: &Path| resolve_include_path_in(&name, root, &self.include_paths);
        // From a macro body, the caller's directory counts as well.
        let callers = x.frames.iter().rev().filter_map(|f| match &f.kind {
            Kind::Macro { back, .. } => Some(back),
            _ => None,
        });
        let path = find(&self.source_root)
            .or_else(|e| callers.map(|dir| find(dir)).find_map(Result::ok).ok_or(e))
            .map_err(|e| fail(e.message))?;
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let files = || {
            x.frames.iter().filter_map(|f| match &f.kind {
                Kind::File { path, .. } => Some(path),
                _ => None,
            })
        };
        // A file that includes itself is not read again while it is open.
        let read_elsewhere = x
            .included
            .get(&canonical)
            .is_some_and(|by| by.is_some_and(|by| by != line.written));
        if read_elsewhere || files().any(|p| *p == canonical) {
            return Ok(());
        }
        if files().count() > MAX_INCLUDE_DEPTH {
            return Err(fail(format!(
                "INCLUDE nested more than {MAX_INCLUDE_DEPTH} levels deep (circular include?)"
            )));
        }
        // Not the canonical path: on Windows that carries a `\\?\` prefix
        // no editor uses, so a debugger could not match it.
        let absolute = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
        let text = match self.file_overlays.get(&absolute) {
            Some(text) => text.clone(),
            None => read_source_file(&path)
                .map_err(|e| fail(format!("cannot read include '{}': {}", path.display(), e)))?,
        };
        // Two files that includes in different places call the same get
        // told apart by their paths.
        let name = match self.include_paths_resolved.get(&name) {
            Some(other) if *other != absolute => path.to_string_lossy().into_owned(),
            _ => name,
        };
        x.files += 1;
        let lines = file_lines(&text, Some(&name), x.files);
        let reader = (taken(&x.open) == Some(true)).then_some(line.written);
        if x.included.insert(canonical.clone(), reader).is_none() {
            self.dependencies.push(path.clone());
        } else {
            self.spend(x, lines.len(), text.len(), origin);
        }
        self.include_paths_resolved.insert(name, absolute);
        // Nested includes are looked up from the including file's own
        // directory: the Amiga headers include their siblings by bare name.
        let back = self.source_root.clone();
        if let Some(parent) = path.parent().filter(|p| *p != Path::new("")) {
            self.source_root = parent.to_path_buf();
        }
        x.frames.push(Frame {
            kind: Kind::File {
                path: canonical,
                back,
            },
            lines,
            next: 0,
            again: 0,
        });
        Ok(())
    }

    /// The lines up to the end of the block that `what` opens: `ENDM` for a
    /// macro, `ENDR` or (as Devpac sources write) `ENDM` for a repetition,
    /// inside which other blocks nest. `None`, reported, if it never ends.
    fn block(
        &mut self,
        x: &mut Expansion,
        end: &str,
        what: &str,
        origin: &SourceOrigin,
    ) -> Result<Option<Vec<Line>>, AsmError> {
        let mut body = Vec::new();
        let mut depth = 1;
        while let Some(line) = self.next_line(x, true)? {
            let mnemonic = split_line(&line.text).1;
            if end == "endm" {
                if mnemonic == "endm" {
                    return Ok(Some(body));
                }
            } else if mnemonic == "endr" || mnemonic == "endm" {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(body));
                }
            } else if matches!(mnemonic.as_str(), "rept" | "irp" | "irpc" | "macro") {
                depth += 1;
            }
            body.push(line);
        }
        if !x.exhausted {
            x.error(format!("{what} without {}", end.to_uppercase()), origin);
        }
        Ok(None)
    }

    fn define_macro(
        &mut self,
        x: &mut Expansion,
        name: String,
        params: Vec<String>,
        body: Vec<Line>,
        taken: Option<bool>,
        origin: &SourceOrigin,
    ) {
        let key = name.to_lowercase();
        // It could never be called: a line that parses as a directive is one.
        if is_directive_name(&key) {
            x.error(
                format!(
                    "macro name '{name}' clashes with the directive of the same name \
                     and could never be invoked — choose another name"
                ),
                origin,
            );
            return;
        }
        let (body, written): (Vec<String>, Vec<_>) =
            body.into_iter().map(|l| (l.text, l.written)).unzip();
        if taken.is_none()
            && self
                .macro_definitions
                .get(&key)
                .is_some_and(|old| old.body != body || old.params != params)
        {
            x.error(
                format!(
                    "MACRO {name} is redefined under a condition that needs an address, \
                     which is not known when macros are expanded"
                ),
                origin,
            );
            return;
        }
        let definition = MacroDefinition {
            name,
            params,
            directory: self.source_root.clone(),
            written,
            body,
        };
        self.macro_definitions.insert(key, definition);
    }

    /// End the innermost macro call. `false` outside of one.
    fn leave_macro(&mut self, x: &mut Expansion, origin: &SourceOrigin) -> bool {
        let depth = x.frames.iter().rev().find_map(|f| match &f.kind {
            Kind::Macro { conditionals, .. } => Some(*conditionals),
            _ => None,
        });
        let Some(depth) = depth else {
            return false;
        };
        let depth = depth.min(x.open.len());
        if taken(&x.open[depth..]).is_none() {
            x.error(
                "MEXIT under a condition that needs an address, \
                 which is not known when macros are expanded"
                    .into(),
                origin,
            );
            return true;
        }
        while !matches!(
            x.frames.last(),
            None | Some(Frame {
                kind: Kind::Macro { .. },
                ..
            })
        ) {
            self.close_frame(x);
        }
        self.close_frame(x);
        // The ENDCs of the conditionals left lie in the part not read.
        for _ in depth..x.open.len() {
            x.emit(" endc".into(), origin.clone());
        }
        x.open.truncate(depth);
        true
    }

    /// Count expanded lines against the limit.
    fn spend(&mut self, x: &mut Expansion, lines: usize, bytes: usize, origin: &SourceOrigin) {
        if !x.exhausted
            && let Err(message) = spend_expansion(&mut self.expansion_used, lines, bytes)
        {
            x.error(message, origin);
            x.exhausted = true;
        }
    }

    /// The label on a line that is replaced by its expansion.
    fn emit_label(&self, x: &mut Expansion, label: Option<String>, origin: &SourceOrigin) {
        if let Some(label) = label {
            x.note_definition(&label, "", "", &[]);
            x.emit(format!("{label}:"), origin.clone());
        }
    }

    fn expand_repeat(
        &mut self,
        x: &mut Expansion,
        label: Option<String>,
        count: &str,
        origin: &SourceOrigin,
    ) -> Result<(), AsmError> {
        let value = x.value(count).and_then(|n| usize::try_from(n).ok());
        // Without a count the body is still skipped, or its ENDR would be
        // reported as closing nothing.
        let Some(body) = self.block(x, "endr", "REPT", origin)? else {
            return Ok(());
        };
        let Some(value) = value else {
            x.error(format!("invalid REPT count: '{count}'"), origin);
            return Ok(());
        };
        self.emit_label(x, label, origin);
        if value > 0 {
            let bytes: usize = body.iter().map(|l| l.text.len() + 1).sum();
            // Refuse a runaway count at once, not after filling the limit.
            let mut trial = self.expansion_used;
            let (lines, bytes) = (
                value.saturating_mul(body.len()),
                value.saturating_mul(bytes),
            );
            if let Err(message) = spend_expansion(&mut trial, lines, bytes) {
                x.error(message, origin);
                x.exhausted = true;
                return Ok(());
            }
            let once: usize = body.iter().map(|l| l.text.len() + 1).sum();
            self.spend(x, body.len(), once, origin);
            x.frames.push(Frame {
                kind: Kind::Repeat,
                lines: Rc::new(body),
                next: 0,
                again: value - 1,
            });
        }
        Ok(())
    }

    fn expand_list(
        &mut self,
        x: &mut Expansion,
        label: Option<String>,
        directive: &str,
        parameter: &str,
        values: &[String],
        origin: &SourceOrigin,
    ) -> Result<(), AsmError> {
        let Some(body) = self.block(x, "endr", &directive.to_uppercase(), origin)? else {
            return Ok(());
        };
        self.emit_label(x, label, origin);
        let name = parameter.strip_prefix('\\').unwrap_or(parameter);
        let mut lines = Vec::new();
        for value in values {
            let names = [(name.to_string(), value.clone())];
            for line in &body {
                let text = substitute(&line.text, &names);
                self.spend(x, 1, text.len() + 1, origin);
                if x.exhausted {
                    return Ok(());
                }
                lines.push(Line {
                    text,
                    origin: line.origin.clone(),
                    written: line.written,
                });
            }
        }
        x.frames.push(Frame {
            kind: Kind::Repeat,
            lines: Rc::new(lines),
            next: 0,
            again: 0,
        });
        Ok(())
    }

    fn expand_call(
        &mut self,
        x: &mut Expansion,
        def: &MacroDefinition,
        label: Option<String>,
        text: &str,
        size: &str,
        origin: &SourceOrigin,
    ) {
        let nested = x
            .frames
            .iter()
            .filter(|f| matches!(f.kind, Kind::Macro { .. }));
        if nested.count() >= MAX_MACRO_DEPTH {
            x.error(
                format!(
                    "macro calls nested more than {MAX_MACRO_DEPTH} deep \
                     (possible unbounded recursion)"
                ),
                origin,
            );
            x.exhausted = true;
            return;
        }
        self.emit_label(x, label, origin);
        self.macro_unique_counter += 1;
        // The arguments by position: an empty one holds its place, so
        // `m ,,5` sets \3 and not \1.
        let arguments: Vec<String> = split_line_positional(text)
            .3
            .iter()
            .map(|a| macro_argument(a).to_string())
            .collect();
        // An argument the call leaves out is empty, not a literal `\1`:
        // the usual test for an optional one is `IFC '\1',''`.
        let argument = |idx: usize| arguments.get(idx).cloned().unwrap_or_default();
        let mut names: Vec<(String, String)> = (0..9)
            .map(|idx| ((idx + 1).to_string(), argument(idx)))
            .collect();
        names.extend(
            def.params
                .iter()
                .enumerate()
                .map(|(idx, name)| (name.clone(), argument(idx))),
        );
        // \@ is a label fragment unique to the call. The underscore makes it
        // usable as a prefix too (`\@BITDEF SET 1<<\3` in exec/types.i).
        names.push(("@".into(), format!("_{:06}", self.macro_unique_counter)));
        // \0 is the size the call was given (`m.w` -> `w`), \# and NARG the
        // number of arguments.
        names.push(("0".into(), size.to_string()));
        let count = arguments.len().to_string();
        names.push(("#".into(), count.clone()));

        // Every line of the expansion points back at the outermost call,
        // the line a reader can navigate to.
        let origin = SourceOrigin {
            macro_name: origin
                .macro_name
                .clone()
                .or_else(|| Some(def.name.to_lowercase())),
            ..origin.clone()
        };
        let mut lines = Vec::with_capacity(def.body.len());
        for (line, written) in def.body.iter().zip(&def.written) {
            let text = replace_word(&substitute(line, &names), "narg", &count);
            self.spend(x, 1, text.len() + 1, &origin);
            if x.exhausted {
                return;
            }
            lines.push(Line {
                text,
                origin: origin.clone(),
                written: *written,
            });
        }
        let back = std::mem::replace(&mut self.source_root, def.directory.clone());
        x.frames.push(Frame {
            kind: Kind::Macro {
                conditionals: x.open.len(),
                back,
            },
            lines: Rc::new(lines),
            next: 0,
            again: 0,
        });
    }
}
