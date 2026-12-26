//! Reading one GAS source file into sections of items.
//!
//! The model keeps what GNU as would put into an object file: per section
//! a list of labels, data, alignments and instructions, plus the file's
//! `.globl`/`.comm` declarations. Nothing here knows addresses; symbols
//! stay names until the files are linked.

use std::collections::{HashMap, HashSet};

use m68k_core::operands::BitfieldSpec;

use super::expr::{Expr, is_sym_char, is_sym_start, parse_escape, parse_expr};

/// What kind of output a section contributes to, in image order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Text,
    Rodata,
    /// `.init_array`, `.init_array.N`: constructor pointers.
    InitArray,
    /// `.fini_array`, `.fini_array.N`: destructor pointers.
    FiniArray,
    Data,
    Bss,
}

#[derive(Debug)]
pub struct SectionModel {
    pub name: String,
    pub class: Class,
    /// `"aMS"`: strings of 1-, 2- or 4-byte characters, ended by a zero
    /// character, which the link may share between files. The entity
    /// size.
    pub merge_strings: Option<u8>,
    /// The signature of the COMDAT group (`"G"`): the link keeps the
    /// group's sections of the first file that has it.
    pub group: Option<String>,
    pub align: u32,
    pub items: Vec<(Item, usize)>,
}

#[derive(Debug, Clone)]
pub enum Item {
    Label(String),
    Bytes(Vec<u8>),
    /// Zero bytes; the only content a BSS section may have.
    Zero(u32),
    Data {
        width: u8,
        expr: Expr,
    },
    Align {
        align: u32,
        fill: i64,
        word: bool,
        max: Option<u32>,
    },
    Insn(Insn),
    RelocTable,
    /// The longword that receives the image's checksum.
    WordSum,
    /// Where GNU as may put long jumps for the `.word a-b` items listed
    /// (section and item index in this file) that do not fit 16 bits: at
    /// the first label after them. Empty unless one overflows.
    WordStub(Vec<(usize, usize)>),
}

#[derive(Debug, Clone)]
pub struct Insn {
    pub mnemonic: String,
    pub size: Option<char>,
    pub ops: Vec<Op>,
    /// A `.fpu` above it says the target has a 68881/68882.
    pub fpu: bool,
}

/// An operand as written; `None` as the base of an index is `%pc`.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    DReg(u8),
    AReg(u8),
    Ind(u8),
    PostInc(u8),
    PreDec(u8),
    Disp(Expr, u8),
    PcDisp(Expr),
    Index {
        base: Option<u8>,
        disp: Expr,
        xn: u8,
        long: bool,
        scale: u8,
    },
    /// `(bd,%dn.l*4)`: an index with the base register suppressed, a
    /// 68020 full-format extension word.
    NoBaseIndex {
        disp: Expr,
        xn: u8,
        long: bool,
        scale: u8,
    },
    Abs(Expr, Option<char>),
    Imm(Expr),
    /// `#0x…` wider than 63 bits: the bit pattern of a floating-point
    /// constant, as GCC writes them (`.d` 64, `.x` 96 bits).
    ImmBits(u128),
    /// A register list, bit 0 = %d0 .. bit 15 = %a7.
    RegList(u16),
    /// `%dh:%dl` of a 64-bit multiply or divide.
    RegPair(u8, u8),
    /// `ea{offset:width}` of a bitfield instruction.
    Bitfield(Box<Op>, BitfieldSpec, BitfieldSpec),
    /// `%fp0`..`%fp7`.
    FpReg(u8),
    /// `%fp2-%fp4/%fp6`, bit n = `%fpn`.
    FpRegList(u8),
    /// `%fpcr`, `%fpsr`, `%fpiar` or a list of them: FPIAR 1, FPSR 2,
    /// FPCR 4.
    FpCtrl(u8),
    Special(&'static str),
}

#[derive(Debug, Default)]
pub struct FileModel {
    pub name: String,
    pub sections: Vec<SectionModel>,
    pub globals: HashSet<String>,
    /// `.weak` names, also in `globals`: a definition elsewhere that is not
    /// weak wins, and without any definition the symbol is 0.
    pub weak: HashSet<String>,
    /// `.set name,expr` and `name = expr`: `(name, expr, line)`.
    pub sets: Vec<(String, Expr, usize)>,
    /// `.comm` symbols that are not `.local`: `(name, size, align, line)`.
    pub commons: Vec<(String, u32, u32, usize)>,
}

/// Errors as `(line, message)`.
pub type LineErrors = Vec<(usize, String)>;

/// Section names whose content is dropped: debug info and notes, which
/// a flat image has no place for.
fn is_discarded(name: &str) -> bool {
    name.starts_with(".debug") || name.starts_with(".note") || name == ".comment"
}

fn class_of(name: &str) -> Option<Class> {
    let is =
        |base: &str| name == base || name.strip_prefix(base).is_some_and(|r| r.starts_with('.'));
    if is(".text") {
        Some(Class::Text)
    } else if is(".rodata") {
        Some(Class::Rodata)
    } else if is(".init_array") {
        Some(Class::InitArray)
    } else if is(".fini_array") {
        Some(Class::FiniArray)
    } else if is(".data") {
        Some(Class::Data)
    } else if is(".bss") {
        Some(Class::Bss)
    } else {
        None
    }
}

/// The location after the source's comments: `|` anywhere and `#` at the
/// start of a line begin one. Strings and character constants are kept.
fn strip_comment(line: &str) -> &str {
    if line.trim_start().starts_with('#') {
        return "";
    }
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' => {
                i += if b.get(i + 1) == Some(&b'\\') { 2 } else { 1 };
            }
            b'|' => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// Splits on `sep` outside parentheses, strings and character constants.
fn split_top(text: &str, sep: u8) -> Vec<&str> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let (mut depth, mut start, mut i) = (0i32, 0, 0);
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' => i += if b.get(i + 1) == Some(&b'\\') { 2 } else { 1 },
            b'(' => depth += 1,
            b')' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start.min(text.len())..]);
    out
}

/// A register `%name`: data and address registers as 0..15, or one of
/// the special registers.
fn register(text: &str) -> Option<Op> {
    let name = text.trim().strip_prefix('%')?.to_ascii_lowercase();
    let n = |s: &str| single_digit(s).filter(|&n| n < 8);
    Some(match name.as_str() {
        "sp" => Op::AReg(7),
        "fp" => Op::AReg(6),
        "sr" => Op::Special("SR"),
        "ccr" => Op::Special("CCR"),
        "usp" => Op::Special("USP"),
        _ => {
            if let Some(d) = name.strip_prefix('d') {
                Op::DReg(n(d)?)
            } else {
                Op::AReg(n(name.strip_prefix('a')?)?)
            }
        }
    })
}

/// An FPU data register `%fpn`.
fn fp_register(text: &str) -> Option<u8> {
    let name = text.trim().strip_prefix('%')?.to_ascii_lowercase();
    single_digit(name.strip_prefix("fp")?).filter(|&n| n < 8)
}

/// A register number: one digit, no sign, no leading zero.
fn single_digit(s: &str) -> Option<u8> {
    match s.as_bytes() {
        [d @ b'0'..=b'9'] => Some(d - b'0'),
        _ => None,
    }
}

/// An FPU control register's bit: FPIAR 1, FPSR 2, FPCR 4.
fn fp_control(text: &str) -> Option<u8> {
    match text.trim().strip_prefix('%')?.to_ascii_lowercase().as_str() {
        "fpiar" => Some(1),
        "fpsr" => Some(2),
        "fpcr" => Some(4),
        _ => None,
    }
}

/// `%fp2-%fp4/%fp6` or `%fpcr/%fpsr`.
fn fp_list(text: &str) -> Option<Op> {
    let mut data = 0u8;
    let mut control = 0u8;
    for part in text.split('/') {
        if let Some(bit) = fp_control(part) {
            control |= bit;
            continue;
        }
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => (fp_register(a)?, fp_register(b)?),
            None => (fp_register(part)?, fp_register(part)?),
        };
        if lo > hi {
            return None;
        }
        for r in lo..=hi {
            data |= 1 << r;
        }
    }
    match (data, control) {
        (d, 0) => Some(Op::FpRegList(d)),
        (0, c) => Some(Op::FpCtrl(c)),
        _ => None,
    }
}

fn reg_number(op: &Op) -> Option<u8> {
    match op {
        Op::DReg(n) => Some(*n),
        Op::AReg(n) => Some(n + 8),
        _ => None,
    }
}

/// An index register with its size and scale: `%d0`, `%d0.l`, `%a1.w*2`,
/// MIT `%d0:l` or `%d0:w:2`. Without a size the index is long, as in GNU
/// as (its `--base-size-default-32`).
fn index_register(text: &str) -> Option<(u8, bool, u8)> {
    let t = text.trim();
    let (t, scale) = match t.split_once('*') {
        Some((r, s)) => (r, s.trim().parse::<u8>().ok()?),
        None => (t, 1),
    };
    let mut parts = t.split([':', '.']);
    let reg = reg_number(&register(parts.next()?)?)?;
    let long = match parts.next().map(|s| s.trim().to_ascii_lowercase()) {
        None => true,
        Some(s) if s == "w" => false,
        Some(s) if s == "l" => true,
        Some(_) => return None,
    };
    let scale = match parts.next() {
        Some(s) if scale == 1 => s.trim().parse::<u8>().ok()?,
        Some(_) => return None,
        None => scale,
    };
    if parts.next().is_some() || ![1, 2, 4, 8].contains(&scale) {
        return None;
    }
    Some((reg, long, scale))
}

/// A register list `%d0-%d2/%a0`.
fn register_list(text: &str) -> Option<u16> {
    let mut mask = 0u16;
    for part in text.split('/') {
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => (reg_number(&register(a)?)?, reg_number(&register(b)?)?),
            None => {
                let r = reg_number(&register(part)?)?;
                (r, r)
            }
        };
        if lo > hi {
            return None;
        }
        for r in lo..=hi {
            mask |= 1 << r;
        }
    }
    Some(mask)
}

/// Per-file parsing state.
struct FileParser {
    model: FileModel,
    current: Option<usize>,
    /// Inside a discarded section: everything but a section switch is
    /// skipped.
    discarding: bool,
    /// `.fpu` is in force.
    fpu: bool,
    locals: HashSet<String>,
    /// Definitions seen so far of each numeric local label.
    numeric: HashMap<u32, u32>,
    /// Where each label so far was defined: its section and how many
    /// items other than labels preceded it there. Two labels with the same
    /// place have nothing but labels between them.
    places: HashMap<String, (usize, usize)>,
    /// Items other than labels so far, per section.
    counts: Vec<usize>,
    /// `.local` + `.comm`: `(name, size, align, line)`.
    local_commons: Vec<(String, u32, u32, usize)>,
    /// Bytes of non-zero `.skip` fill so far, which are held in memory.
    filled: u64,
    /// `.word a-b` items since the last label: `(section, item)`.
    broken: Vec<(usize, usize)>,
    errors: LineErrors,
}

impl FileParser {
    fn local_name(&self, n: u32, forward: bool) -> String {
        let count = self.numeric.get(&n).copied().unwrap_or(0);
        let k = if forward { count + 1 } else { count };
        // `\u{1}` cannot appear in a source symbol, so these never clash.
        format!(".L{n}\u{1}{k}")
    }

    fn expr(&self, text: &str) -> Result<Expr, String> {
        parse_expr(text, &|n, f| self.local_name(n, f))
    }

    fn switch_section(
        &mut self,
        name: &str,
        flags: Option<&str>,
        entsize: Option<&str>,
        group: Option<&str>,
    ) -> Result<(), String> {
        if is_discarded(name) {
            self.discarding = true;
            return Ok(());
        }
        self.discarding = false;
        let class = class_of(name).ok_or_else(|| {
            format!(
                "section '{name}' is not supported (only .text*, .rodata*, .data*, .bss*, \
                 .init_array*, .fini_array*)"
            )
        })?;
        let flags = flags.unwrap_or("");
        let group = match (flags.contains('G'), group.map(str::trim)) {
            (false, _) => None,
            (true, Some(g)) if !g.is_empty() => Some(g.to_string()),
            (true, _) => return Err(format!("section '{name}': a group (\"G\") needs a name")),
        };
        // The same name in another group is another section, as in GNU as.
        if let Some(i) = self
            .model
            .sections
            .iter()
            .position(|s| s.name == name && s.group == group)
        {
            self.current = Some(i);
            return Ok(());
        }
        let merge = if flags.contains('M') {
            match (flags.contains('S'), entsize.map(str::trim)) {
                (true, Some("1")) => Some(1),
                (true, Some("2")) => Some(2),
                (true, Some("4")) => Some(4),
                _ => {
                    return Err(format!(
                        "section '{name}': only string merging (\"aMS\",@progbits,N with N 1, 2 \
                         or 4) is supported"
                    ));
                }
            }
        } else {
            None
        };
        if merge.is_some() && class == Class::Bss {
            return Err(format!("section '{name}': a BSS section cannot be merged"));
        }
        // GNU as gives the three standard sections a 4-byte alignment;
        // every other one starts at 1 and grows with its `.align`s.
        let align = if matches!(name, ".text" | ".data" | ".bss") {
            4
        } else {
            1
        };
        self.model.sections.push(SectionModel {
            name: name.to_string(),
            class,
            merge_strings: merge,
            group,
            align,
            items: Vec::new(),
        });
        self.current = Some(self.model.sections.len() - 1);
        Ok(())
    }

    fn section(&mut self) -> &mut SectionModel {
        let i = self.current.unwrap_or(0);
        &mut self.model.sections[i]
    }

    /// The place the next item of the current section takes.
    fn place(&self) -> (usize, usize) {
        let i = self.current.unwrap_or(0);
        (i, self.counts.get(i).copied().unwrap_or(0))
    }

    /// A `d(%an)` operand, or `(%an)` when GNU as knows `d` is 0 while
    /// reading the line: a constant 0, or labels it has already seen at
    /// one place, such as `.L2-.L1` with only labels between them. A
    /// difference it cannot know yet (a label further down, an item
    /// between) keeps the 16-bit form, as it does.
    fn disp(&self, e: Expr, n: u8) -> Op {
        // Each place is a symbol of its own: the value is known to be 0
        // only when the places cancel and the constant is 0.
        let known = e
            .eval(
                &mut |name: &str| self.places.get(name).copied().ok_or_else(String::new),
                Some(self.place()),
            )
            .ok()
            .filter(|lin| lin.terms.is_empty())
            .map(|lin| lin.k);
        if known == Some(0) {
            Op::Ind(n)
        } else {
            Op::Disp(e, n)
        }
    }

    /// `.set sym,expr`: `sym` stands for the value of `expr`, which may
    /// name symbols defined anywhere.
    fn set(&mut self, sym: &str, expr: &str, line: usize) -> Result<(), String> {
        if !sym.bytes().next().is_some_and(is_sym_start) || !sym.bytes().all(is_sym_char) {
            return Err(format!("bad symbol name '{sym}'"));
        }
        let expr = self.expr(expr)?;
        self.model.sets.push((sym.to_string(), expr, line));
        Ok(())
    }

    fn push(&mut self, item: Item, line: usize) -> Result<(), String> {
        if let Item::Label(name) = &item {
            let place = self.place();
            self.places.insert(name.clone(), place);
        } else {
            let i = self.current.unwrap_or(0);
            if self.counts.len() <= i {
                self.counts.resize(i + 1, 0);
            }
            self.counts[i] += 1;
        }
        let sec = self.section();
        if sec.class == Class::Bss {
            let ok = match &item {
                Item::Label(_) | Item::Zero(_) => true,
                Item::Align { fill, .. } => *fill == 0,
                Item::Bytes(b) => b.iter().all(|&b| b == 0),
                _ => false,
            };
            if !ok {
                return Err(format!(
                    "section '{}' holds no data: only zeros may go there",
                    sec.name
                ));
            }
            if let Item::Bytes(b) = item {
                sec.items.push((Item::Zero(b.len() as u32), line));
                return Ok(());
            }
        }
        if let Item::Align { align, .. } = item {
            sec.align = sec.align.max(align);
        }
        sec.items.push((item, line));
        Ok(())
    }

    fn statement(&mut self, stmt: &str, line: usize) -> Result<(), String> {
        let mut rest = stmt.trim();
        // Labels: `name:` (or a numeric `1:`), any number of them.
        loop {
            let b = rest.as_bytes();
            let mut i = 0;
            let numeric = b.first().is_some_and(u8::is_ascii_digit);
            if numeric {
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            } else if b.first().is_some_and(|&c| is_sym_start(c)) {
                while i < b.len() && is_sym_char(b[i]) {
                    i += 1;
                }
            }
            if i == 0 || b.get(i) != Some(&b':') {
                break;
            }
            let name = &rest[..i];
            rest = rest[i + 1..].trim_start();
            // A numeric label counts even where it is dropped: `1b` after
            // it refers to it, as in GNU as.
            let name = if numeric {
                let n: u32 = name.parse().map_err(|_| format!("bad label '{name}'"))?;
                *self.numeric.entry(n).or_insert(0) += 1;
                self.local_name(n, false)
            } else {
                name.to_string()
            };
            if !self.discarding {
                if !self.broken.is_empty() && self.section().class != Class::Bss {
                    let words = std::mem::take(&mut self.broken);
                    self.push(Item::WordStub(words), line)?;
                }
                self.push(Item::Label(name), line)?;
            }
        }
        if rest.is_empty() {
            return Ok(());
        }
        if let Some((sym, expr)) = rest.split_once('=')
            && !expr.starts_with('=')
            && !sym.trim().is_empty()
            && sym.trim().bytes().all(is_sym_char)
            && sym
                .trim()
                .as_bytes()
                .first()
                .is_some_and(|&c| is_sym_start(c))
        {
            if self.discarding {
                return Ok(());
            }
            return self.set(sym.trim(), expr.trim(), line);
        }
        let (word, args) = match rest.find(|c: char| c.is_ascii_whitespace()) {
            Some(i) => (&rest[..i], rest[i..].trim()),
            None => (rest, ""),
        };
        let lower = word.to_ascii_lowercase();
        if lower.starts_with('.') {
            self.directive(&lower, args, line)
        } else if self.discarding {
            Ok(())
        } else {
            let insn = self.instruction(&lower, args)?;
            self.push(Item::Insn(insn), line)
        }
    }

    fn args<'a>(&self, args: &'a str) -> Vec<&'a str> {
        if args.trim().is_empty() {
            Vec::new()
        } else {
            split_top(args, b',').into_iter().map(str::trim).collect()
        }
    }

    fn const_arg(&self, text: &str) -> Result<i64, String> {
        self.expr(text)?
            .const_value()
            .ok_or_else(|| format!("'{text}' must be a constant"))
    }

    fn directive(&mut self, name: &str, args: &str, line: usize) -> Result<(), String> {
        match name {
            ".text" | ".data" | ".bss" if args.is_empty() => {
                return self.switch_section(name, None, None, None);
            }
            ".text" | ".data" | ".bss" => {
                return Err(format!("subsections ({name} {args}) are not supported"));
            }
            ".section" => {
                let a = self.args(args);
                let name = a.first().map(|s| s.trim_matches('"')).unwrap_or("");
                let flags = a.get(1).map(|f| f.trim_matches('"'));
                // `name,"flags",@type[,entsize][,group,comdat]`: the entity
                // size comes first when the section is mergeable.
                let (entsize, group) = if flags.is_some_and(|f| f.contains('M')) {
                    (a.get(3).copied(), a.get(4).copied())
                } else {
                    (None, a.get(3).copied())
                };
                return self.switch_section(name, flags, entsize, group);
            }
            // Information for tools that read object files: no bytes.
            ".type" | ".size" | ".ident" | ".file" | ".loc" | ".hidden" | ".internal"
            | ".protected" => return Ok(()),
            n if n.starts_with(".cfi_") => return Ok(()),
            // Not a directive of GNU as, which has `-m68881` only.
            ".fpu" => {
                if !matches!(args.trim(), "68881" | "68882") {
                    return Err(".fpu takes 68881 or 68882".into());
                }
                self.fpu = true;
                return Ok(());
            }
            _ => {}
        }
        if self.discarding {
            match name {
                // Not tied to a section: they still count.
                ".globl" | ".global" | ".local" | ".comm" => {}
                // These would leave the dropped section; refused below as
                // everywhere else rather than skipped with what follows.
                ".previous" | ".pushsection" | ".popsection" => {}
                _ => return Ok(()),
            }
        }
        let a = self.args(args);
        match name {
            ".globl" | ".global" => {
                for s in a {
                    self.model.globals.insert(s.to_string());
                }
            }
            ".weak" => {
                for s in a {
                    self.model.globals.insert(s.to_string());
                    self.model.weak.insert(s.to_string());
                }
            }
            ".set" | ".equ" => {
                let [sym, expr] = a.as_slice() else {
                    return Err(format!("{name} needs a name and a value"));
                };
                self.set(sym, expr, line)?;
            }
            ".local" => {
                for s in a {
                    self.locals.insert(s.to_string());
                }
            }
            ".comm" => {
                let [sym, size, rest @ ..] = a.as_slice() else {
                    return Err(".comm needs a name and a size".into());
                };
                let size = u32::try_from(self.const_arg(size)?).map_err(|_| "bad .comm size")?;
                let align = match rest {
                    [align] => {
                        u32::try_from(self.const_arg(align)?).map_err(|_| "bad .comm alignment")?
                    }
                    _ => return Err(".comm needs an alignment (.comm name,size,align)".into()),
                };
                if !align.is_power_of_two() {
                    return Err(format!(".comm alignment {align} is not a power of 2"));
                }
                if self.locals.contains(*sym) {
                    // GNU as allocates a local common in a subsection of
                    // .bss that follows everything else there.
                    self.local_commons
                        .push((sym.to_string(), size, align, line));
                } else {
                    self.model
                        .commons
                        .push((sym.to_string(), size, align, line));
                }
            }
            ".align" | ".balign" | ".balignw" | ".p2align" => {
                let n = self.const_arg(a.first().ok_or("alignment missing")?)?;
                let align = if name == ".p2align" {
                    1u32.checked_shl(n as u32).filter(|_| (0..32).contains(&n))
                } else {
                    u32::try_from(n).ok().filter(|n| n.is_power_of_two())
                }
                .ok_or_else(|| format!("alignment {n} is not a power of 2"))?;
                let fill = match a.get(1) {
                    Some(f) if !f.is_empty() => self.const_arg(f)?,
                    _ => 0,
                };
                let max = match a.get(2) {
                    Some(m) => Some(u32::try_from(self.const_arg(m)?).map_err(|_| "bad maximum")?),
                    None => None,
                };
                let word = name == ".balignw";
                self.push(
                    Item::Align {
                        align,
                        fill,
                        word,
                        max,
                    },
                    line,
                )?;
            }
            ".byte" | ".word" | ".short" | ".long" | ".int" => {
                let width = match name {
                    ".byte" => 1,
                    ".word" | ".short" => 2,
                    _ => 4,
                };
                if a.is_empty() {
                    return Err(format!("{name} needs a value"));
                }
                for v in a {
                    let expr = self.expr(v)?;
                    // A difference of two symbols in a word may not fit:
                    // GNU as then redirects it through a jump.
                    if width == 2 && is_difference(&expr) {
                        let sec = self.current.unwrap_or(0);
                        let item = self.model.sections[sec].items.len();
                        self.broken.push((sec, item));
                    }
                    self.push(Item::Data { width, expr }, line)?;
                }
            }
            ".string" | ".asciz" | ".ascii" => {
                for s in a {
                    let mut bytes = string_literal(s)?;
                    if name != ".ascii" {
                        bytes.push(0);
                    }
                    self.push(Item::Bytes(bytes), line)?;
                }
            }
            ".base64" => {
                for s in a {
                    let text = s
                        .strip_prefix('"')
                        .and_then(|t| t.strip_suffix('"'))
                        .ok_or(".base64 needs a quoted string")?;
                    self.push(Item::Bytes(base64(text)?), line)?;
                }
            }
            ".zero" | ".skip" | ".space" => {
                let n = u32::try_from(self.const_arg(a.first().ok_or("size missing")?)?)
                    .map_err(|_| format!("bad {name} size"))?;
                let fill = match a.get(1) {
                    Some(f) => self.const_arg(f)?,
                    None => 0,
                };
                if n == 0 {
                    // GNU as ignores an empty fill; it is not an item.
                } else if fill == 0 {
                    self.push(Item::Zero(n), line)?;
                } else {
                    self.filled += u64::from(n);
                    if self.filled > u64::from(super::MAX_IMAGE) {
                        return Err(format!(
                            "{name}: more than {} bytes of fill",
                            super::MAX_IMAGE
                        ));
                    }
                    self.push(Item::Bytes(vec![fill as u8; n as usize]), line)?;
                }
            }
            ".reloc_table" | ".wordsum" => {
                if !a.is_empty() {
                    return Err(format!("{name} takes no arguments"));
                }
                if self.section().class == Class::Bss {
                    return Err(format!(
                        "{name} must be in a section that is stored in the image"
                    ));
                }
                let item = if name == ".wordsum" {
                    Item::WordSum
                } else {
                    Item::RelocTable
                };
                self.push(item, line)?;
            }
            _ => return Err(format!("unsupported directive '{name}'")),
        }
        Ok(())
    }

    fn instruction(&self, mnemonic: &str, args: &str) -> Result<Insn, String> {
        let (base, size) = match mnemonic.rsplit_once('.') {
            Some((b, s)) if matches!(s, "b" | "w" | "l" | "s") => (b, s.chars().next()),
            // The FPU's double, extended and packed formats.
            Some((b, s)) if b.starts_with('f') && matches!(s, "d" | "x" | "p") => {
                (b, s.chars().next())
            }
            Some(_) => return Err(format!("bad size suffix in '{mnemonic}'")),
            None => (mnemonic, None),
        };
        let ops = self
            .args(args)
            .into_iter()
            .map(|t| self.operand(t))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Insn {
            // GNU as reads `mov` as `move`; GCC writes it at times.
            mnemonic: if base == "mov" { "move" } else { base }.to_string(),
            size,
            ops,
            fpu: self.fpu,
        })
    }

    fn operand(&self, text: &str) -> Result<Op, String> {
        let t = text.trim();
        if let Some(imm) = t.strip_prefix('#') {
            // A hex literal beyond i64 is a floating-point bit pattern.
            if let Some(hex) = imm.trim().strip_prefix("0x")
                && i64::from_str_radix(hex, 16).is_err()
                && let Ok(bits) = u128::from_str_radix(hex, 16)
            {
                return Ok(Op::ImmBits(bits));
            }
            return Ok(Op::Imm(self.expr(imm)?));
        }
        if let Some(n) = fp_register(t) {
            return Ok(Op::FpReg(n));
        }
        if let Some(bit) = fp_control(t) {
            return Ok(Op::FpCtrl(bit));
        }
        if t.to_ascii_lowercase().starts_with("%fp")
            && (t.contains('/') || t.contains('-'))
            && let Some(list) = fp_list(t)
        {
            return Ok(list);
        }
        if let Some(spec) = t.strip_suffix('}')
            && let Some((ea, spec)) = spec.rsplit_once('{')
        {
            let (offset, width) = spec
                .split_once(':')
                .ok_or_else(|| format!("bad bitfield '{t}'"))?;
            let field = |f: &str| match register(f) {
                Some(Op::DReg(n)) => Ok(BitfieldSpec::DataReg(n)),
                _ => f
                    .trim()
                    .strip_prefix('#')
                    .and_then(|v| self.expr(v).ok()?.const_value())
                    .map(BitfieldSpec::Immediate)
                    .ok_or_else(|| format!("bad bitfield '{t}'")),
            };
            if ea.contains('{') {
                return Err(format!("bad bitfield '{t}'"));
            }
            let ea = self.operand(ea)?;
            return Ok(Op::Bitfield(Box::new(ea), field(offset)?, field(width)?));
        }
        if let Some(r) = register(t) {
            return Ok(r);
        }
        if let Some((h, l)) = t.split_once(':')
            && let (Some(Op::DReg(h)), Some(Op::DReg(l))) = (register(h), register(l))
        {
            return Ok(Op::RegPair(h, l));
        }
        if t.starts_with('%') && (t.contains('/') || t.contains('-')) && !t.contains('@') {
            return register_list(t)
                .map(Op::RegList)
                .ok_or_else(|| format!("bad register list '{t}'"));
        }
        if let Some((reg, mit)) = t.split_once('@') {
            return self.mit_operand(reg, mit, t);
        }
        if let Some(inner) = t.strip_prefix("-(").and_then(|r| r.strip_suffix(')'))
            && let Some(Op::AReg(n)) = register(inner)
        {
            return Ok(Op::PreDec(n));
        }
        if let Some(inner) = t.strip_prefix('(').and_then(|r| r.strip_suffix(")+"))
            && let Some(Op::AReg(n)) = register(inner)
        {
            return Ok(Op::PostInc(n));
        }
        // An explicit absolute size: `4.w`, `sym+12.l`, `(x).w`.
        let lower = t.to_ascii_lowercase();
        if let Some(size) = [".w", ".l"].iter().find(|s| lower.ends_with(*s))
            && !t.contains('%')
        {
            let body = &t[..t.len() - 2];
            return Ok(Op::Abs(self.expr(body)?, size.chars().nth(1)));
        }
        if t.ends_with(')')
            && let Some(open) = last_group(t)
        {
            let inner = &t[open + 1..t.len() - 1];
            if inner.contains('%') {
                return self.paren_operand(&t[..open], inner, t);
            }
        }
        if t.contains('%') {
            return Err(format!("cannot parse operand '{t}'"));
        }
        Ok(Op::Abs(self.expr(t)?, None))
    }

    /// `disp(...)` and `(disp,...)` forms; `prefix` is the displacement
    /// written before the parentheses.
    fn paren_operand(&self, prefix: &str, inner: &str, whole: &str) -> Result<Op, String> {
        let parts: Vec<&str> = split_top(inner, b',').into_iter().map(str::trim).collect();
        let bad = || format!("cannot parse operand '{whole}'");
        let mut disp: Option<&str> = (!prefix.trim().is_empty()).then_some(prefix.trim());
        let mut regs = parts.as_slice();
        if let Some((first, rest)) = regs.split_first()
            && !first.starts_with('%')
        {
            if disp.is_some() {
                return Err(bad());
            }
            disp = Some(first);
            regs = rest;
        }
        let disp_expr = match disp {
            Some(d) => self.expr(d)?,
            None => Expr::Num(0),
        };
        // A lone index register, `sym(%d0.l*4)` or `(%a1.l)`: no base.
        if let [x] = regs
            && !matches!(register(x), Some(Op::AReg(_)))
            && !x.eq_ignore_ascii_case("%pc")
        {
            let (xn, long, scale) = index_register(x).ok_or_else(bad)?;
            return Ok(Op::NoBaseIndex {
                disp: disp_expr,
                xn,
                long,
                scale,
            });
        }
        let base = match regs.first() {
            Some(r) if r.eq_ignore_ascii_case("%pc") => None,
            Some(r) => match register(r) {
                Some(Op::AReg(n)) => Some(n),
                _ => return Err(bad()),
            },
            None => return Err(bad()),
        };
        match regs {
            [_] => Ok(match (base, disp) {
                (None, _) => Op::PcDisp(disp_expr),
                (Some(n), None) => Op::Ind(n),
                (Some(n), Some(_)) => self.disp(disp_expr, n),
            }),
            [_, x] => {
                let (xn, long, scale) = index_register(x).ok_or_else(bad)?;
                Ok(Op::Index {
                    base,
                    disp: disp_expr,
                    xn,
                    long,
                    scale,
                })
            }
            _ => Err(bad()),
        }
    }

    /// MIT syntax: `%a0@`, `%a0@+`, `%a0@-`, `%a0@(d)`, `%pc@(d,%d0:w)`.
    fn mit_operand(&self, reg: &str, rest: &str, whole: &str) -> Result<Op, String> {
        let bad = || format!("cannot parse operand '{whole}'");
        let base = if reg.trim().eq_ignore_ascii_case("%pc") {
            None
        } else {
            match register(reg) {
                Some(Op::AReg(n)) => Some(n),
                _ => return Err(bad()),
            }
        };
        let rest = rest.trim();
        match (base, rest) {
            (Some(n), "") => return Ok(Op::Ind(n)),
            (Some(n), "+") => return Ok(Op::PostInc(n)),
            (Some(n), "-") => return Ok(Op::PreDec(n)),
            _ => {}
        }
        let inner = rest
            .strip_prefix('(')
            .and_then(|r| r.strip_suffix(')'))
            .ok_or_else(bad)?;
        let parts: Vec<&str> = split_top(inner, b',').into_iter().map(str::trim).collect();
        let disp = self.expr(parts.first().ok_or_else(bad)?)?;
        match (parts.as_slice(), base) {
            ([_], None) => Ok(Op::PcDisp(disp)),
            ([_], Some(n)) => Ok(self.disp(disp, n)),
            ([_, x], base) => {
                let (xn, long, scale) = index_register(x).ok_or_else(bad)?;
                Ok(Op::Index {
                    base,
                    disp,
                    xn,
                    long,
                    scale,
                })
            }
            _ => Err(bad()),
        }
    }
}

/// `a-b` or `a-b+n` with two distinct symbols: what GNU as keeps as a
/// difference (`O_subtract`) until the end.
fn is_difference(e: &Expr) -> bool {
    let mut names: Vec<String> = Vec::new();
    let lin = e.eval(
        &mut |name: &str| {
            Ok(match names.iter().position(|n| n == name) {
                Some(i) => i,
                None => {
                    names.push(name.to_string());
                    names.len() - 1
                }
            })
        },
        None,
    );
    matches!(lin, Ok(l) if l.terms.len() == 2 && {
        let mut c: Vec<i64> = l.terms.iter().map(|t| t.1).collect();
        c.sort_unstable();
        c == [-1, 1]
    })
}

/// The start of the last top-level parenthesised group of `t`, which
/// ends `t`.
fn last_group(t: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, c) in t.bytes().enumerate().rev() {
        match c {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The bytes of a `"..."` literal; adjacent literals (`"ab" "cd"`) are
/// joined, as GNU as does.
fn string_literal(s: &str) -> Result<Vec<u8>, String> {
    let b = s.trim().as_bytes();
    let bad = || format!("expected a quoted string, got {s}");
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    loop {
        if b.get(i) != Some(&b'"') {
            return Err(bad());
        }
        i += 1;
        loop {
            match b.get(i) {
                None => return Err(bad()),
                Some(b'"') => break,
                Some(_) => {
                    let (c, used) = parse_escape(&b[i..]).ok_or("bad escape in string")?;
                    out.push(c);
                    i += used;
                }
            }
        }
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if i == b.len() {
            return Ok(out);
        }
    }
}

/// Standard base64 with `=` padding.
fn base64(text: &str) -> Result<Vec<u8>, String> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let data = text.trim_end_matches('=').as_bytes();
    if !text.len().is_multiple_of(4) || text.len() - data.len() > 2 {
        return Err("malformed .base64 string".into());
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    for chunk in data.chunks(4) {
        let mut acc = 0u32;
        for &c in chunk {
            acc = (acc << 6) | value(c).ok_or("bad character in .base64 string")?;
        }
        acc <<= 6 * (4 - chunk.len());
        out.extend_from_slice(&acc.to_be_bytes()[1..chunk.len()]);
    }
    Ok(out)
}

/// Reads one source file.
pub fn parse_file(name: &str, text: &str) -> (FileModel, LineErrors) {
    let mut p = FileParser {
        model: FileModel {
            name: name.to_string(),
            ..Default::default()
        },
        current: None,
        discarding: false,
        fpu: false,
        locals: HashSet::new(),
        numeric: HashMap::new(),
        places: HashMap::new(),
        counts: Vec::new(),
        local_commons: Vec::new(),
        filled: 0,
        broken: Vec::new(),
        errors: Vec::new(),
    };
    // GNU as creates these three in every object, in this order.
    for s in [".text", ".data", ".bss"] {
        let _ = p.switch_section(s, None, None, None);
    }
    p.current = Some(0);
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        for stmt in split_top(strip_comment(raw), b';') {
            if let Err(e) = p.statement(stmt, line) {
                p.errors.push((line, e));
            }
        }
    }
    let _ = p.switch_section(".bss", None, None, None);
    for (name, size, align, line) in std::mem::take(&mut p.local_commons) {
        let items = [
            Item::Align {
                align,
                fill: 0,
                word: false,
                max: None,
            },
            Item::Label(name),
            Item::Zero(size),
        ];
        for item in items {
            if let Err(e) = p.push(item, line) {
                p.errors.push((line, e));
            }
        }
    }
    (p.model, p.errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(text: &str) -> Op {
        let (m, e) = parse_file("t.s", &format!(" tst.l {text}\n"));
        assert!(e.is_empty(), "{e:?}");
        match &m.sections[0].items[0].0 {
            Item::Insn(i) => i.ops[0].clone(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn operand_forms() {
        let sym = |s: &str| Expr::Sym(s.into());
        assert_eq!(op("%d3"), Op::DReg(3));
        assert_eq!(op("%sp"), Op::AReg(7));
        assert_eq!(op("%fp"), Op::AReg(6));
        assert_eq!(op("(%a0)"), Op::Ind(0));
        assert_eq!(op("(%sp)+"), Op::PostInc(7));
        assert_eq!(op("-(%sp)"), Op::PreDec(7));
        assert_eq!(op("%a0@-"), Op::PreDec(0));
        assert_eq!(op("8(%sp)"), Op::Disp(Expr::Num(8), 7));
        assert_eq!(
            op("(-8,%fp)"),
            Op::Disp(Expr::Neg(Box::new(Expr::Num(8))), 6)
        );
        assert_eq!(
            op("(%a0,%d0.l)"),
            Op::Index {
                base: Some(0),
                disp: Expr::Num(0),
                xn: 0,
                long: true,
                scale: 1
            }
        );
        assert_eq!(
            op(".L4(%pc,%d0.l)"),
            Op::Index {
                base: None,
                disp: sym(".L4"),
                xn: 0,
                long: true,
                scale: 1
            }
        );
        assert_eq!(
            op("%pc@(2,%d0:w)"),
            Op::Index {
                base: None,
                disp: Expr::Num(2),
                xn: 0,
                long: false,
                scale: 1
            }
        );
        assert_eq!(op("(reverse.isra.0)"), Op::Abs(sym("reverse.isra.0"), None));
        assert_eq!(op("4.w"), Op::Abs(Expr::Num(4), Some('w')));
        assert_eq!(op("#0x10"), Op::Imm(Expr::Num(16)));
        assert_eq!(op("%d2-%d3/%a2"), Op::RegList(0x040C));
        assert_eq!(op("lf(%pc)"), Op::PcDisp(sym("lf")));
    }

    #[test]
    fn known_zero_displacements_are_dropped() {
        let src = "\tpea 0(%sp)\n\tpea %sp@(1-1)\n.La:\n.Lb:\n\ttst.l .Lb-.La(%a0)\n\
                   \ttst.l .Ld-.Lc(%a0)\n.Lc:\n.Ld:\n.Le:\n\t.align 2\n.Lf:\n\ttst.l .Lf-.Le(%a0)\n\
                   .Lg:\n\t.zero 0\n.Lh:\n\ttst.l .Lh-.Lg(%a0)\n\ttst.l 0(%a0,%d0.l)\n\ttst.l 0(%pc)\n";
        let (m, e) = parse_file("t.s", src);
        assert!(e.is_empty(), "{e:?}");
        let ops: Vec<Op> = m.sections[0]
            .items
            .iter()
            .filter_map(|i| match &i.0 {
                Item::Insn(insn) => Some(insn.ops[0].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ops[0], Op::Ind(7));
        assert_eq!(ops[1], Op::Ind(7));
        assert_eq!(ops[2], Op::Ind(0));
        // Labels not seen yet, or an alignment between: GNU as keeps (d16,An).
        assert!(matches!(ops[3], Op::Disp(..)));
        assert!(matches!(ops[4], Op::Disp(..)));
        // `.zero 0` is no item.
        assert_eq!(ops[5], Op::Ind(0));
        assert!(matches!(ops[6], Op::Index { .. }));
        assert!(matches!(ops[7], Op::PcDisp(_)));
    }

    #[test]
    fn comments_strings_and_statements() {
        let src = "#APP\n| 1311 \"x.h\" 1\n\t.string \"a|b\\n\" | c\n1: .byte 1 ; .byte 2b\n";
        let (m, e) = parse_file("t.s", src);
        assert!(e.is_empty(), "{e:?}");
        let items: Vec<_> = m.sections[0].items.iter().map(|i| &i.0).collect();
        assert!(matches!(items[0], Item::Bytes(b) if b == b"a|b\n\0"));
        assert!(matches!(items[1], Item::Label(l) if l == ".L1\u{1}1"));
        assert!(matches!(items[3], Item::Data { expr: Expr::Sym(s), .. } if s == ".L2\u{1}0"));
    }

    #[test]
    fn base64_decodes() {
        assert_eq!(base64("AQMDBAQFBg==").unwrap(), [1, 3, 3, 4, 4, 5, 6]);
        assert_eq!(
            base64("GZMNChoKAA==").unwrap(),
            [0x19, 0x93, 0x0d, 0x0a, 0x1a, 0x0a, 0]
        );
        assert!(base64("AQ=").is_err());
    }

    #[test]
    fn unknown_sections_and_directives_are_errors() {
        let (_, e) = parse_file(
            "t.s",
            "\t.section .ctors\n\t.symver x,y\n\t.section .debug_info\n\t.uleb128 4\n",
        );
        assert_eq!(e.len(), 2, "{e:?}");
    }
}
