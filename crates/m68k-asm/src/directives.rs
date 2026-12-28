//! Assembler directives: EQU, LABEL, ALIGN, EVEN, INCLUDE, INCBIN, SECTION.
//!
//! Directives are handled during both passes:
//! - **Pass 1**: Define symbols (EQU), calculate sizes (ALIGN, INCBIN), track sections
//! - **Pass 2**: Generate padding (ALIGN, EVEN), embed binary data (INCBIN)

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use m68k_core::errors::AsmError;

use crate::assembler::{AssembledInstruction, SymbolTable};

// ---------------------------------------------------------------------------
// Section types
// ---------------------------------------------------------------------------

/// Named section for code/data organization.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SectionKind {
    /// Code section (readable, executable).
    Text,
    /// Initialized data section.
    Data,
    /// Uninitialized data section (BSS).
    Bss,
    /// Custom named section.
    Named(String),
}

impl SectionKind {
    pub fn from_name(name: &str) -> Self {
        match name {
            "text" | "TEXT" | "code" | "CODE" => SectionKind::Text,
            "data" | "DATA" => SectionKind::Data,
            "bss" | "BSS" => SectionKind::Bss,
            _ => SectionKind::Named(name.to_string()),
        }
    }

    pub fn name(&self) -> &str {
        match self {
            SectionKind::Text => "text",
            SectionKind::Data => "data",
            SectionKind::Bss => "bss",
            SectionKind::Named(n) => n,
        }
    }
}

/// A section with its own location counter and assembled instructions.
#[derive(Debug, Clone)]
pub struct Section {
    pub kind: SectionKind,
    /// The type keyword from `SECTION name,TYPE`, when one was given.
    ///
    /// A distinctly named section keeps its name as its identity (the
    /// reference assembler emits one hunk per name), so `kind` alone cannot
    /// say whether `SECTION mydata,DATA` is code or data. Without this the
    /// hunk writer mapped every `Named` section to `HUNK_CODE`, turning a
    /// declared data section into executable code in the output file.
    pub declared_kind: Option<SectionKind>,
    /// Memory the loader must allocate the section in, from a `_C`/`_F`
    /// type suffix or a `CHIP`/`FAST` argument.
    pub memory: Memory,
    /// Position of this section's first `SECTION` directive in the source.
    ///
    /// Sections live in a `HashMap`, whose iteration order is arbitrary, so
    /// output writers previously sorted by address and then by name. With
    /// every section based at 0 that reduced to alphabetical order, which
    /// can put a BSS or data hunk first — and hunk 0 is where `LoadSeg()`
    /// enters. The reference assembler emits declaration order; this field
    /// is what lets us do the same.
    pub order: usize,
    pub origin: u32,
    pub pc: u32,
    /// The addresses `DS` reserved space at, lowest to highest.
    pub reserved: Option<(u32, u32)>,
    /// Whether the current pass has been in this section yet.
    entered: bool,
    pub instructions: Vec<AssembledInstruction>,
}

impl Section {
    pub fn new(kind: SectionKind, origin: u32) -> Self {
        Self::with_order(kind, origin, 0)
    }

    /// Like [`Self::new`], but recording where the section was declared.
    pub fn with_order(kind: SectionKind, origin: u32, order: usize) -> Self {
        Self {
            kind,
            declared_kind: None,
            memory: Memory::Any,
            order,
            origin,
            pc: origin,
            reserved: None,
            entered: false,
            instructions: Vec::new(),
        }
    }

    /// The section kind that output writers should act on: the explicitly
    /// declared type if there was one, otherwise the kind inferred from the
    /// section name.
    pub fn effective_kind(&self) -> &SectionKind {
        self.declared_kind.as_ref().unwrap_or(&self.kind)
    }

    pub fn size_bytes(&self) -> usize {
        self.instructions.iter().map(|i| i.size_bytes()).sum()
    }

    /// The section's reserved size, including space that advances the
    /// location counter without emitting anything — `DS`/`DCB` in a BSS
    /// section being the normal case.
    ///
    /// [`Self::size_bytes`] only sums emitted instructions, so a section
    /// containing nothing but `DS.B 1024` measured as zero bytes and was
    /// dropped from the output entirely. Any code referencing a label in it
    /// then pointed at nothing.
    pub fn reserved_size(&self) -> usize {
        self.end_addr().saturating_sub(self.base_addr()) as usize
    }

    /// Whether this section contributes anything to the output: either
    /// emitted instructions or reserved space.
    pub fn is_empty(&self) -> bool {
        self.instructions.is_empty() && self.reserved.is_none()
    }

    /// Base address of this section's actual content: the lowest address it
    /// emits or reserves something at. Distinct from `origin`, which only reflects an
    /// explicit `SECTION name,origin` argument and is left stale (at its
    /// `SectionManager::new`/`switch_section` default) if the source instead
    /// used `ORG` to relocate the section's location counter.
    pub fn base_addr(&self) -> u32 {
        self.instructions
            .iter()
            .map(|i| i.pc)
            .chain(self.reserved.map(|(from, _)| from))
            .min()
            .unwrap_or(self.origin)
    }

    /// The address after the highest one it emits or reserves something at.
    fn end_addr(&self) -> u32 {
        self.instructions
            .iter()
            .map(|i| i.pc.saturating_add(i.size_bytes() as u32))
            .chain(self.reserved.map(|(_, to)| to))
            .max()
            .unwrap_or(self.origin)
    }

    /// The source line that emits something other than zeros into a BSS
    /// section, which has no contents in the file.
    pub fn line_of_bss_data(&self) -> Option<Option<usize>> {
        (*self.effective_kind() == SectionKind::Bss)
            .then(|| {
                self.instructions
                    .iter()
                    .find(|i| i.words.iter().any(|w| *w != 0))
            })
            .flatten()
            .map(|i| i.line_no)
    }

    /// Render this section's instructions to bytes, laid out relative to
    /// [`Self::base_addr`] with any gaps (e.g. from `DS`, which advances the
    /// location counter without emitting an instruction) filled with zero
    /// bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        if self.instructions.is_empty() {
            return Vec::new();
        }
        let base_addr = self.base_addr();
        let last_addr = self
            .instructions
            .iter()
            .map(|i| i.pc + i.size_bytes() as u32)
            .max()
            .unwrap_or(base_addr);
        let mut bytes = vec![0u8; (last_addr - base_addr) as usize];
        for instr in &self.instructions {
            // Byte-wise, bounded by the instruction's real length: a DC.B
            // run of odd length must not pad into the next entry (see
            // `AssembledInstruction::byte_len`).
            let offset = (instr.pc - base_addr) as usize;
            let limit = instr.size_bytes();
            let mut written = 0usize;
            for word in &instr.words {
                for b in [(word >> 8) as u8, (word & 0xFF) as u8] {
                    if written >= limit {
                        break;
                    }
                    let pos = offset + written;
                    if pos < bytes.len() {
                        bytes[pos] = b;
                    }
                    written += 1;
                }
            }
        }
        bytes
    }
}

// ---------------------------------------------------------------------------
// Directive processing result
// ---------------------------------------------------------------------------

/// Result of processing a directive in pass 1 or pass 2.
#[derive(Debug)]
pub struct DirectiveResult {
    /// Bytes to emit (0 for directives like EQU that produce no code).
    pub bytes_emitted: u32,
    /// Whether this directive changes the current PC (e.g., ORG, SECTION).
    pub pc_changed: bool,
    /// New PC value if `pc_changed` is true.
    pub new_pc: Option<u32>,
}

impl DirectiveResult {
    pub fn none() -> Self {
        Self {
            bytes_emitted: 0,
            pc_changed: false,
            new_pc: None,
        }
    }

    pub fn with_bytes(bytes: u32) -> Self {
        Self {
            bytes_emitted: bytes,
            pc_changed: false,
            new_pc: None,
        }
    }

    pub fn with_pc(pc: u32) -> Self {
        Self {
            bytes_emitted: 0,
            pc_changed: true,
            new_pc: Some(pc),
        }
    }
}

// ---------------------------------------------------------------------------
// Section manager
// ---------------------------------------------------------------------------

/// Manages multiple sections with independent location counters.
#[derive(Debug, Default)]
pub struct SectionManager {
    sections: HashMap<SectionKind, Section>,
    current_section: Option<SectionKind>,
    default_origin: u32,
    /// Incremented for each newly created section, giving every one a
    /// stable declaration index despite the HashMap.
    next_order: usize,
    /// Origins for sections created later, keyed by kind. Lets the hunk
    /// writer re-assemble with one section moved to find its relocations.
    origin_overrides: HashMap<SectionKind, u32>,
}

impl SectionManager {
    pub fn new(default_origin: u32) -> Self {
        let mut mgr = Self {
            sections: HashMap::new(),
            current_section: None,
            default_origin,
            // The default text section below takes order 0; starting here
            // too made the first declared section tie with it, and the
            // HashMap then decided which one became hunk 0 (the entry).
            next_order: 1,
            origin_overrides: HashMap::new(),
        };
        // Create default text section
        mgr.sections.insert(
            SectionKind::Text,
            Section::new(SectionKind::Text, default_origin),
        );
        mgr.current_section = Some(SectionKind::Text);
        mgr
    }

    pub fn current_section(&self) -> Option<&Section> {
        self.current_section
            .as_ref()
            .and_then(|k| self.sections.get(k))
    }

    pub fn current_section_mut(&mut self) -> Option<&mut Section> {
        let key = self.current_section.clone();
        key.and_then(|k| self.sections.get_mut(&k))
    }

    pub fn current_pc(&self) -> u32 {
        self.current_section()
            .map(|s| s.pc)
            .unwrap_or(self.default_origin)
    }

    pub fn set_current_pc(&mut self, pc: u32) {
        if let Some(section) = self.current_section_mut() {
            section.pc = pc;
        }
    }

    pub fn switch_section(&mut self, kind: SectionKind) {
        if !self.sections.contains_key(&kind) {
            let order = self.next_order;
            self.next_order += 1;
            let origin = self
                .origin_overrides
                .get(&kind)
                .copied()
                .unwrap_or(self.default_origin);
            self.sections.insert(
                kind.clone(),
                Section::with_order(kind.clone(), origin, order),
            );
        }
        if let Some(section) = self.sections.get_mut(&kind) {
            section.entered = true;
        }
        self.current_section = Some(kind);
    }

    /// Start a pass over the source: back in the default text section.
    ///
    /// A pass that began wherever the previous one ended put everything
    /// before the first `SECTION` directive into the last declared section,
    /// so a source opening with code and declaring `SECTION gfx,DATA_C`
    /// later came out as one chip-RAM data hunk holding the code.
    ///
    /// Every section's location counter goes back to its origin too: the
    /// pass that follows replays the source and moves them again.
    pub fn restart_pass(&mut self) {
        self.current_section = Some(SectionKind::Text);
        for section in self.sections.values_mut() {
            section.pc = section.origin;
            section.reserved = None;
            section.entered = false;
        }
    }

    /// Record that `DS` reserves `from..to` in the current section.
    pub fn note_reserved(&mut self, from: u32, to: u32) {
        if let Some(section) = self.current_section_mut() {
            let (low, high) = section.reserved.unwrap_or((from, to));
            section.reserved = Some((low.min(from), high.max(to)));
        }
    }

    /// Fail if a BSS section holds data: a file that only stores its length
    /// would lose it.
    pub(crate) fn check_bss(&self) -> Result<(), AsmError> {
        for (kind, section) in self.iter_sections() {
            if let Some(line_no) = section.line_of_bss_data() {
                let message = format!(
                    "section {} is BSS and cannot hold initialised data",
                    kind.name()
                );
                return Err(AsmError {
                    line_no,
                    ..AsmError::new(message)
                });
            }
        }
        Ok(())
    }

    /// Place a section (other than the default text section, which follows
    /// the assembler origin) at `origin` when it is first declared. An
    /// explicit `SECTION name,origin` still wins.
    pub fn set_origin_override(&mut self, kind: SectionKind, origin: u32) {
        self.origin_overrides.insert(kind, origin);
    }

    pub fn add_instruction(&mut self, instr: AssembledInstruction) {
        if let Some(section) = self.current_section_mut() {
            section.instructions.push(instr);
        }
    }

    pub fn get_section(&self, kind: &SectionKind) -> Option<&Section> {
        self.sections.get(kind)
    }

    /// Iterate sections in the order they were declared in the source.
    ///
    /// The backing map is unordered; output writers need a stable order,
    /// and it has to be declaration order rather than anything derived from
    /// addresses or names — hunk 0 of an executable is its entry point.
    pub fn iter_sections(&self) -> impl Iterator<Item = (&SectionKind, &Section)> {
        let mut all: Vec<(&SectionKind, &Section)> = self.sections.iter().collect();
        all.sort_by_key(|(_, s)| s.order);
        all.into_iter()
    }
}

// ---------------------------------------------------------------------------
// File inclusion tracking
// ---------------------------------------------------------------------------

/// Tracks included files to prevent infinite recursion.
#[derive(Debug, Default)]
pub struct IncludeStack {
    files: Vec<PathBuf>,
}

impl IncludeStack {
    pub fn new() -> Self {
        Self { files: Vec::new() }
    }

    pub fn push(&mut self, path: PathBuf) -> Result<(), AsmError> {
        if self.files.contains(&path) {
            return Err(AsmError::new(format!(
                "circular INCLUDE detected: {}",
                path.display()
            )));
        }
        self.files.push(path);
        Ok(())
    }

    pub fn pop(&mut self) {
        self.files.pop();
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.files.iter().any(|p| p == path)
    }
}

// ---------------------------------------------------------------------------
// Directive handlers
// ---------------------------------------------------------------------------

/// Handle EQU directive in pass 1.
///
/// Syntax: `LABEL EQU expression`
/// Defines `LABEL` with the value of `expression`. Produces no code.
pub fn handle_equ(
    label: &Option<String>,
    args: &[String],
    symbols: &mut SymbolTable,
    _pc: u32,
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("EQU requires a value", line_no));
    }
    if args.len() > 1 {
        return Err(AsmError::with_line("EQU takes one value", line_no));
    }

    let value = parse_simple_expr(&args[0], symbols, _pc)
        .map_err(|e| AsmError::with_line(format!("invalid EQU expression: {}", e), line_no))?;

    let name = label.as_ref().ok_or_else(|| {
        AsmError::with_line("EQU requires a label (e.g., 'MYCONST EQU $10')", line_no)
    })?;

    symbols
        .define(name, value as u32, Some(line_no))
        .map_err(|e| AsmError::with_line(format!("EQU: {}", e.message), line_no))?;
    symbols.set_constant(name, value, Some(line_no));

    Ok(DirectiveResult::none())
}

/// Handle SET directive (like EQU but allows redefinition).
///
/// Syntax: `LABEL SET expression`
pub fn handle_set(
    label: &Option<String>,
    args: &[String],
    symbols: &mut SymbolTable,
    pc: u32,
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("SET requires a value", line_no));
    }
    if args.len() > 1 {
        return Err(AsmError::with_line("SET takes one value", line_no));
    }

    let value = parse_simple_expr(&args[0], symbols, pc)
        .map_err(|e| AsmError::with_line(format!("invalid SET expression: {}", e), line_no))?;

    let name = label
        .as_ref()
        .ok_or_else(|| AsmError::with_line("SET requires a label", line_no))?;

    // SET may give its own symbols a new value, but not a label or an EQU
    // constant: `n equ 1` / `n set 2` silently changed every later use.
    if symbols.get(name).is_some_and(|e| e.defined) && !symbols.is_set(name) {
        return Err(AsmError::with_line(
            format!("symbol '{name}' already defined"),
            line_no,
        ));
    }
    symbols.set_constant(name, value, Some(line_no));
    symbols.mark_set(name);

    Ok(DirectiveResult::none())
}

/// Handle ALIGN directive in pass 1 (size estimation) and pass 2 (code generation).
///
/// Syntax: `ALIGN <bit_count>[, ignored]`
///
/// The argument is a **bit count**, not a byte count: it aligns to the next
/// address whose low `bit_count` bits are zero, so `ALIGN 2` reaches a
/// 4-byte boundary and `ALIGN 4` a 16-byte one. This matches the Motorola
/// syntax module of the reference assembler, whose manual defines it as
/// "insert as many zero bytes as required to reach an address where
/// `<bit_count>` low order bits are zero" — verified by measurement across
/// starting offsets.
///
/// Two consequences that a byte-count reading gets wrong, both seen in real
/// sources: `ALIGN 0` is a no-op rather than an error (`align 0,4` is how
/// the Shrinkler headers spell "do nothing"), and odd counts like `ALIGN 3`
/// are perfectly legal rather than "not a power of two".
///
/// A second argument is **accepted and ignored** — the reference assembler
/// ignores it too (`align 2,$ff` still pads with zeroes), so it is not a
/// fill value despite looking like one. Padding is always zero bytes; the
/// `$4E71` (NOP) fill belongs to `CNOP`, not here.
pub fn handle_align_pass1(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line(
            "ALIGN requires alignment value",
            line_no,
        ));
    }

    let bit_count = parse_simple_expr(&args[0], symbols, pc)
        .map_err(|e| AsmError::with_line(format!("invalid ALIGN expression: {}", e), line_no))?;

    // 31 bits is already the whole address space; beyond that the shift
    // below would overflow rather than mean anything.
    if !(0..=31).contains(&bit_count) {
        return Err(AsmError::with_line(
            format!("ALIGN bit count must be 0..31, got {}", bit_count),
            line_no,
        ));
    }

    let alignment = 1u32 << bit_count;
    let bytes = if pc.is_multiple_of(alignment) {
        0
    } else {
        alignment - (pc % alignment)
    };

    check_padding(bytes, line_no)?;
    Ok(DirectiveResult::with_bytes(bytes))
}

/// Refuse padding no output could hold: `ALIGN` takes a number of bits, so
/// `ALIGN 30` asks for up to a gigabyte.
pub(crate) fn check_padding(bytes: u32, line_no: usize) -> Result<(), AsmError> {
    if u64::from(bytes) > crate::output::MAX_IMAGE_SIZE {
        return Err(AsmError::with_line(
            format!("alignment needs {bytes} bytes of padding, more than an image can hold"),
            line_no,
        ));
    }
    Ok(())
}

/// Handle ALIGN in pass 2 - generate padding words.
pub fn handle_align_pass2(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    line_no: usize,
    source: &str,
) -> Result<(DirectiveResult, Option<AssembledInstruction>), AsmError> {
    let result = handle_align_pass1(args, symbols, pc, line_no)?;

    if result.bytes_emitted == 0 {
        return Ok((result, None));
    }

    // Padding is zero bytes, and the count may be odd — aligning from an
    // odd PC to the next even one emits a single byte. The old code filled
    // whole NOP words, which both wrote the wrong bytes and could not
    // express an odd length at all; `byte_len` carries the exact count.
    let byte_count = result.bytes_emitted as usize;
    let words = vec![0u16; byte_count.div_ceil(2)];

    let instr = AssembledInstruction {
        cpu: None,
        pc,
        words,
        line_no: Some(line_no),
        source: Some(source.to_string()),
        byte_len: Some(byte_count),
    };

    Ok((result, Some(instr)))
}

/// Handle EVEN directive - pad to word boundary if needed.
pub fn handle_even_pass1(pc: u32) -> DirectiveResult {
    if !pc.is_multiple_of(2) {
        // One pad byte, matching handle_even_pass2.
        DirectiveResult::with_bytes(1)
    } else {
        DirectiveResult::none()
    }
}

/// Handle EVEN in pass 2 - generate padding if needed.
pub fn handle_even_pass2(
    pc: u32,
    line_no: usize,
    source: &str,
) -> (DirectiveResult, Option<AssembledInstruction>) {
    if !pc.is_multiple_of(2) {
        // Exactly one byte is needed to reach the next word boundary, and
        // it is a zero fill, not a NOP: EVEN aligns data, so the padding
        // is never executed. Emitting a full 0x4E71 word here both added
        // a byte too many and put executable bytes in the middle of a
        // data block.
        let instr = AssembledInstruction {
            cpu: None,
            pc,
            words: vec![0x0000],
            line_no: Some(line_no),
            source: Some(source.to_string()),
            byte_len: Some(1),
        };
        (DirectiveResult::with_bytes(1), Some(instr))
    } else {
        (DirectiveResult::none(), None)
    }
}

/// Recognize a Motorola/AmigaDOS section-type keyword.
///
/// `SECTION name,TYPE` is how essentially every real Amiga source declares
/// a section, and the type — not the name — decides what kind it is:
/// `SECTION mycode,CODE` is a code section despite the name. The memory
/// attribute suffixes (`_C` chip, `_F` fast, `_P` public) are accepted and
/// ignored, since this assembler resolves everything to absolute addresses
/// and never emits the hunk memory flags they control.
/// Memory requirement of a section, carried into the hunk header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Memory {
    #[default]
    Any,
    Chip,
    Fast,
}

impl Memory {
    /// From a type suffix (`DATA_C`) or a separate memory argument (`CHIP`).
    fn parse(word: &str) -> Option<Memory> {
        let upper = word.trim().to_ascii_uppercase();
        let tag = upper.rsplit_once('_').map_or(upper.as_str(), |(_, t)| t);
        match tag {
            "C" | "CHIP" => Some(Memory::Chip),
            "F" | "FAST" => Some(Memory::Fast),
            "P" | "PUBLIC" => Some(Memory::Any),
            _ => None,
        }
    }
}

fn section_type_keyword(arg: &str) -> Option<SectionKind> {
    let upper = arg.trim().to_ascii_uppercase();
    let base = upper
        .split_once('_')
        .map(|(b, _)| b)
        .unwrap_or(upper.as_str());
    match base {
        "CODE" | "TEXT" => Some(SectionKind::Text),
        "DATA" => Some(SectionKind::Data),
        "BSS" => Some(SectionKind::Bss),
        _ => None,
    }
}

/// Handle SECTION directive.
///
/// Syntax: `SECTION name`, `SECTION name,TYPE` (the standard Motorola form,
/// where TYPE is CODE/DATA/BSS with an optional `_C`/`_F`/`_P` suffix), or
/// `SECTION name,origin` as a local extension.
///
/// The type form used to be rejected outright: the second argument was only
/// ever parsed as an origin expression, so `SECTION code,CODE` failed with
/// "undefined symbol: CODE" — which is to say the spelling every real Amiga
/// source uses did not assemble at all.
pub fn handle_section(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    sections: &mut SectionManager,
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("SECTION requires a name", line_no));
    }

    // Leaving a section: keep where it got to. Only the encoding pass
    // tracked this before, so in the sizing pass a second
    // `SECTION code` restarted at the section's origin and every label
    // after it was assigned an address inside the first part.
    sections.set_current_pc(pc);

    let section_name = args[0].trim();
    let declared_kind = args.get(1).and_then(|a| section_type_keyword(a));
    // The *name* is a section's identity, the type only says what kind of
    // hunk it becomes: the reference assembler emits two separate hunks for
    // `SECTION alpha,CODE` followed by `SECTION beta,CODE` (verified), so
    // collapsing both onto SectionKind::Text would merge them wrongly.
    // A distinctly named section therefore stays Named, and its declared
    // type is recorded separately for the output writers.
    let kind = match &declared_kind {
        Some(k) if SectionKind::from_name(section_name) == *k => k.clone(),
        Some(_) => SectionKind::Named(section_name.to_string()),
        None => SectionKind::from_name(section_name),
    };

    // Optional origin argument — only when the second argument is not a
    // section type.
    if args.len() > 1 && declared_kind.is_none() {
        let origin = parse_simple_expr(&args[1], symbols, pc)
            .map_err(|e| AsmError::with_line(format!("invalid SECTION origin: {}", e), line_no))?
            as u32;

        // Where the section starts, the first time a pass gets there.
        let entered = |s: &Section| s.entered || s.pc != s.origin;
        if !sections.get_section(&kind).is_some_and(entered) {
            sections.switch_section(kind.clone());
            if let Some(section) = sections.sections.get_mut(&kind) {
                section.origin = origin;
                section.pc = origin;
            }
        }
    }

    sections.switch_section(kind.clone());

    // Record the declared type on the (now existing) section so the ELF and
    // hunk writers can emit a named section as data or BSS rather than
    // defaulting every one of them to code.
    if let Some(declared) = declared_kind
        && let Some(section) = sections.sections.get_mut(&kind)
    {
        section.declared_kind = Some(declared);
        // `DATA_C`, or `DATA,CHIP` as a third argument. Dropping this put
        // bitplanes and samples in fast RAM, where the custom chips cannot
        // reach them.
        let memory = args[1]
            .contains('_')
            .then(|| Memory::parse(&args[1]))
            .flatten();
        let memory = match (memory, args.get(2)) {
            (Some(m), _) => m,
            (None, Some(arg)) => Memory::parse(arg).ok_or_else(|| {
                AsmError::with_line(
                    format!("unknown SECTION memory type: {}", arg.trim()),
                    line_no,
                )
            })?,
            (None, None) => Memory::Any,
        };
        section.memory = memory;
    }

    Ok(DirectiveResult::with_pc(sections.current_pc()))
}

/// Handle ORG directive.
pub fn handle_org(
    args: &[String],
    symbols: &SymbolTable,
    _pc: u32,
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("ORG requires an address", line_no));
    }

    let addr = parse_simple_expr(&args[0], symbols, _pc)
        .map_err(|e| AsmError::with_line(format!("invalid ORG address: {}", e), line_no))?;
    let addr = address32(addr, line_no)?;

    Ok(DirectiveResult::with_pc(addr))
}

/// `value` as an address, which has 32 bits.
pub(crate) fn address32(value: i64, line_no: usize) -> Result<u32, AsmError> {
    if (-(1i64 << 31)..1i64 << 32).contains(&value) {
        Ok(value as u32)
    } else {
        Err(AsmError::with_line(
            format!("address {value} does not fit in 32 bits"),
            line_no,
        ))
    }
}

/// Largest source file INCLUDE reads.
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// Read an included source file, refusing anything that is not a regular
/// file or is implausibly large: `/dev/zero` or a FIFO would otherwise be
/// read until memory runs out.
pub fn read_source_file(path: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > MAX_SOURCE_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("larger than {MAX_SOURCE_BYTES} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SOURCE_BYTES).read_to_end(&mut bytes)?;
    Ok(decode_source(bytes))
}

/// First of the 128 private-use characters that stand for the bytes
/// $80-$FF of a source that is not UTF-8.
const RAW_BYTES: u32 = 0xF780;

/// The text of a source file. Amiga sources and the system headers are
/// commonly Latin-1. A file that is not UTF-8 keeps each of its bytes above
/// $7F as one private-use character, which [`source_bytes`] turns back, so
/// that a string in `DC.B` holds the bytes of the file.
pub fn decode_source(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| {
        e.as_bytes()
            .iter()
            .map(|&b| match b {
                0..=0x7F => char::from(b),
                _ => char::from_u32(RAW_BYTES + u32::from(b & 0x7F)).unwrap_or('?'),
            })
            .collect()
    })
}

/// The byte of the file that `c` stands for, if it is one of the characters
/// [`decode_source`] made up.
fn raw_byte(c: char) -> Option<u8> {
    let offset = u32::from(c).checked_sub(RAW_BYTES)?;
    u8::try_from(offset)
        .ok()
        .filter(|b| *b < 0x80)
        .map(|b| b | 0x80)
}

/// The bytes `text` has in the source file.
fn source_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        match raw_byte(c) {
            Some(byte) => out.push(byte),
            None => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out
}

/// `text` for a message: the bytes of a source that is not UTF-8 are read as
/// Latin-1.
pub(crate) fn printable(text: &str) -> String {
    text.chars()
        .map(|c| raw_byte(c).map_or(c, char::from))
        .collect()
}

/// Largest INCBIN block: the 68000's 24-bit address space.
const MAX_INCBIN_BYTES: u64 = 16 * 1024 * 1024;

/// Resolve an INCBIN line to the file and the byte range it embeds,
/// without reading the data.
///
/// The size comes from the file's metadata, so a device such as
/// `/dev/zero` or a huge file is refused instead of being read whole into
/// memory, and a negative or out-of-range offset or length is an error
/// instead of a panic on the slice.
fn incbin_range(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    source_root: &Path,
    include_paths: &[PathBuf],
    line_no: usize,
) -> Result<(PathBuf, u64, u64), AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("INCBIN requires a filename", line_no));
    }
    let filename = strip_quotes(&args[0]);
    // Searched like INCLUDE: next to the source, then each -I directory.
    let path = resolve_include_path_in(filename, source_root, include_paths)?;
    let cannot = |e: &dyn std::fmt::Display| {
        AsmError::with_line(
            format!("cannot read file '{}': {}", path.display(), e),
            line_no,
        )
    };
    let meta = fs::metadata(&path).map_err(|e| cannot(&e))?;
    if !meta.is_file() {
        return Err(cannot(&"not a regular file"));
    }
    let file_len = meta.len();

    let value = |idx: usize, what: &str| -> Result<Option<u64>, AsmError> {
        let Some(text) = args.get(idx) else {
            return Ok(None);
        };
        let v = parse_simple_expr(text, symbols, pc)
            .map_err(|e| AsmError::with_line(format!("invalid INCBIN {what}: {e}"), line_no))?;
        u64::try_from(v)
            .map(Some)
            .map_err(|_| AsmError::with_line(format!("INCBIN {what} {v} is negative"), line_no))
    };
    let offset = value(1, "offset")?.unwrap_or(0);
    if offset > file_len {
        return Err(AsmError::with_line(
            format!("INCBIN offset {offset} is past the end of the {file_len}-byte file"),
            line_no,
        ));
    }
    let available = file_len - offset;
    let length = value(2, "length")?.map_or(available, |l| l.min(available));
    if length > MAX_INCBIN_BYTES {
        return Err(AsmError::with_line(
            format!("INCBIN of {length} bytes exceeds the {MAX_INCBIN_BYTES}-byte limit"),
            line_no,
        ));
    }
    Ok((path, offset, length))
}

/// Handle INCBIN directive in pass 1.
///
/// Syntax: `INCBIN "filename"[, offset[, length]]`
/// Embeds binary file data.
pub fn handle_incbin_pass1(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    source_root: &Path,
    include_paths: &[PathBuf],
    line_no: usize,
) -> Result<DirectiveResult, AsmError> {
    let (_, _, length) = incbin_range(args, symbols, pc, source_root, include_paths, line_no)?;
    // Round up to even
    Ok(DirectiveResult::with_bytes(((length + 1) & !1) as u32))
}

/// Handle INCBIN in pass 2 - emit the actual binary data.
pub fn handle_incbin_pass2(
    args: &[String],
    symbols: &SymbolTable,
    pc: u32,
    source_root: &Path,
    include_paths: &[PathBuf],
    line_no: usize,
    source: &str,
) -> Result<(DirectiveResult, Option<AssembledInstruction>), AsmError> {
    use std::io::{Read, Seek, SeekFrom};
    let (path, offset, length) =
        incbin_range(args, symbols, pc, source_root, include_paths, line_no)?;
    let cannot = |e: std::io::Error| {
        AsmError::with_line(
            format!("cannot read file '{}': {}", path.display(), e),
            line_no,
        )
    };
    let mut file = fs::File::open(&path).map_err(cannot)?;
    file.seek(SeekFrom::Start(offset)).map_err(cannot)?;
    let mut sliced = Vec::with_capacity(length as usize);
    file.take(length).read_to_end(&mut sliced).map_err(cannot)?;
    if sliced.len() as u64 != length {
        // The file shrank between the passes; pass 1's size would be wrong.
        return Err(AsmError::with_line(
            format!("file '{}' changed while assembling", path.display()),
            line_no,
        ));
    }

    // Convert bytes to words (big-endian), padding with 0 if odd
    let mut words = Vec::new();
    let mut i = 0;
    while i < sliced.len() {
        let hi = sliced[i] as u16;
        let lo = if i + 1 < sliced.len() {
            sliced[i + 1] as u16
        } else {
            0x00
        };
        words.push((hi << 8) | lo);
        i += 2;
    }

    let bytes = ((sliced.len() + 1) & !1) as u32;

    let instr = AssembledInstruction {
        cpu: None,
        pc,
        words,
        line_no: Some(line_no),
        source: Some(source.to_string()),
        byte_len: None,
    };

    Ok((DirectiveResult::with_bytes(bytes), Some(instr)))
}

/// Handle INCLUDE directive - returns the included source text.
///
/// Syntax: `INCLUDE "filename"`
/// Recursively includes another source file.
pub fn handle_include(
    args: &[String],
    include_stack: &mut IncludeStack,
    source_root: &Path,
    line_no: usize,
) -> Result<String, AsmError> {
    handle_include_in(args, include_stack, source_root, &[], line_no)
}

/// Like [`handle_include`], with additional `-I` search directories.
pub fn handle_include_in(
    args: &[String],
    include_stack: &mut IncludeStack,
    source_root: &Path,
    include_paths: &[PathBuf],
    line_no: usize,
) -> Result<String, AsmError> {
    if args.is_empty() {
        return Err(AsmError::with_line("INCLUDE requires a filename", line_no));
    }

    let filename = strip_quotes(&args[0]);
    let path = resolve_include_path_in(filename, source_root, include_paths)
        .map_err(|e| AsmError::with_line(e.message, line_no))?;

    if include_stack.contains(&path) {
        return Err(AsmError::with_line(
            format!("circular INCLUDE: {}", path.display()),
            line_no,
        ));
    }

    let content = read_source_file(&path).map_err(|e| {
        AsmError::with_line(
            format!("cannot read file '{}': {}", path.display(), e),
            line_no,
        )
    })?;

    include_stack.push(path)?;
    Ok(content)
}

// ---------------------------------------------------------------------------
// Expression evaluation (simple, for directives)
// ---------------------------------------------------------------------------

/// Parse a simple expression string into an i64 value.
///
/// Supports: $hex, %binary, decimal, symbols, basic operators (+, -, *, /, &, |, ^, <<, >>),
/// unary minus, HIGH()/LOW() functions, and `$` for current PC.
pub fn parse_simple_expr(text: &str, symbols: &SymbolTable, pc: u32) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty expression".to_string());
    }

    // Tokenize the expression
    let tokens = tokenize_expr(text, pc)?;
    check_nesting(&tokens)?;
    let mut pos = 0;
    let value = parse_expr_or(&tokens, &mut pos, symbols)?;
    // Anything left over is a syntax error: `1+2)` used to evaluate to 3
    // and `1.5` to 1 without a word.
    if pos < tokens.len() {
        return Err(format!("unexpected text in expression: {text}"));
    }
    Ok(value)
}

/// The value of an expression that does not read the location counter, with
/// `defined` answering `DEFINED()`; `None` if either is not known.
pub(crate) fn evaluate_constant(
    text: &str,
    symbols: &SymbolTable,
    defined: impl Fn(&str) -> Option<bool>,
) -> Option<i64> {
    let mut tokens = tokenize_expr(text.trim(), 0).ok()?;
    let elsewhere = tokenize_expr(text.trim(), 1).ok()?;
    let reads_pc = tokens
        .iter()
        .zip(&elsewhere)
        .any(|pair| matches!(pair, (ExprToken::Num(here), ExprToken::Num(there)) if here != there));
    if reads_pc {
        return None;
    }
    while let Some(at) = position_of_defined(&tokens) {
        let ExprToken::Ident(name) = tokens.get(at + 2)? else {
            return None;
        };
        let value = i64::from(defined(name)?);
        tokens.get(at + 3)?;
        tokens.splice(at..at + 4, [ExprToken::Num(value)]);
    }
    check_nesting(&tokens).ok()?;
    let mut pos = 0;
    let value = parse_expr_or(&tokens, &mut pos, symbols).ok()?;
    (pos == tokens.len()).then_some(value)
}

/// Whether an expression names a symbol that `matches`.
pub(crate) fn names_symbol(text: &str, matches: impl Fn(&str) -> bool) -> bool {
    tokenize_expr(text.trim(), 0).is_ok_and(|tokens| {
        tokens
            .iter()
            .any(|t| matches!(t, ExprToken::Ident(name) if matches(name)))
    })
}

/// Whether an expression asks `DEFINED()`.
pub(crate) fn asks_defined(text: &str) -> bool {
    tokenize_expr(text, 0).is_ok_and(|tokens| position_of_defined(&tokens).is_some())
}

fn position_of_defined(tokens: &[ExprToken]) -> Option<usize> {
    tokens.windows(2).position(|pair| {
        matches!(pair, [ExprToken::Ident(name), ExprToken::LParen]
            if name == "DEFINED" || name == "defined")
    })
}

/// Expressions are evaluated in 64 bits; a result outside that range is an
/// error rather than a silently wrapped value.
fn overflow() -> String {
    "arithmetic overflow in expression".to_string()
}

#[derive(Debug, Clone)]
enum ExprToken {
    Num(i64),
    Ident(String),
    Op(String),
    LParen,
    RParen,
    Comma,
}

/// Deepest parenthesis nesting and longest operator run an expression may
/// have. The parser recurses once per level of either; source that is
/// fed in (or generated) with thousands of them overflowed the stack and
/// aborted the process.
const MAX_EXPR_NESTING: usize = 64;

fn check_nesting(tokens: &[ExprToken]) -> Result<(), String> {
    let (mut depth, mut run) = (0usize, 0usize);
    for token in tokens {
        match token {
            ExprToken::LParen => depth += 1,
            ExprToken::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        run = if matches!(token, ExprToken::Op(_)) {
            run + 1
        } else {
            0
        };
        if depth > MAX_EXPR_NESTING || run > MAX_EXPR_NESTING {
            return Err(format!(
                "expression nested more than {MAX_EXPR_NESTING} levels deep"
            ));
        }
    }
    Ok(())
}

fn tokenize_expr(text: &str, pc: u32) -> Result<Vec<ExprToken>, String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];

        // Skip whitespace
        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // String literal - shouldn't appear in numeric expressions but handle gracefully
        if ch == '"' || ch == '\'' {
            let quote = ch;
            i += 1;
            let mut s = String::new();
            while i < chars.len() && (chars[i] != quote || chars.get(i + 1) == Some(&quote)) {
                if chars[i] == quote {
                    // A doubled quote stands for one, as in DC.B.
                    s.push(quote);
                    i += 1;
                } else if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    match chars[i] {
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        '0' => s.push('\0'),
                        '\\' => s.push('\\'),
                        '"' => s.push('"'),
                        '\'' => s.push('\''),
                        _ => {
                            s.push('\\');
                            s.push(chars[i]);
                        }
                    }
                } else {
                    s.push(chars[i]);
                }
                i += 1;
            }
            if i < chars.len() {
                i += 1; // skip closing quote
            }
            // A character constant: up to four bytes packed big-endian and
            // right-justified, so 'ab' is $6162 and 'Hell' is $48656C6C.
            // Taking only the first byte made `CMPI.L #'Hell',D0` compare
            // against 'H' without any message.
            let bytes = source_bytes(&s);
            if bytes.is_empty() || bytes.len() > 4 {
                return Err(format!(
                    "character constant {quote}{s}{quote} must have 1 to 4 characters"
                ));
            }
            tokens.push(ExprToken::Num(
                bytes.iter().fold(0i64, |v, &b| (v << 8) | b as i64),
            ));
            continue;
        }

        // Hex: $FF or standalone $ (current PC)
        if ch == '$' {
            if i + 1 < chars.len() && chars[i + 1].is_ascii_hexdigit() {
                let start = i + 1;
                i += 1;
                while i < chars.len() && chars[i].is_ascii_hexdigit() {
                    i += 1;
                }
                let hex_str: String = chars[start..i].iter().collect();
                let value = i64::from_str_radix(&hex_str, 16)
                    .map_err(|_| format!("invalid hex: ${}", hex_str))?;
                tokens.push(ExprToken::Num(value));
            } else {
                // Standalone $ = current PC
                tokens.push(ExprToken::Num(pc as i64));
                i += 1;
            }
            continue;
        }

        // Hex: 0xFF
        if ch == '0' && i + 1 < chars.len() && chars[i + 1] == 'x' {
            let start = i + 2;
            i += 2;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            let hex_str: String = chars[start..i].iter().collect();
            let value = i64::from_str_radix(&hex_str, 16)
                .map_err(|_| format!("invalid hex: 0x{}", hex_str))?;
            tokens.push(ExprToken::Num(value));
            continue;
        }

        // Binary: %1010 — only where an operand is expected. After an
        // operand, `%` is the modulo operator: `x%10` is x mod 10, not x
        // followed by the binary literal %10.
        let expects_operand = matches!(
            tokens.last(),
            None | Some(ExprToken::Op(_) | ExprToken::LParen | ExprToken::Comma)
        );
        if ch == '%'
            && expects_operand
            && i + 1 < chars.len()
            && (chars[i + 1] == '0' || chars[i + 1] == '1')
        {
            let start = i + 1;
            i += 1;
            while i < chars.len() && (chars[i] == '0' || chars[i] == '1') {
                i += 1;
            }
            let bin_str: String = chars[start..i].iter().collect();
            let value = i64::from_str_radix(&bin_str, 2)
                .map_err(|_| format!("invalid binary: %{}", bin_str))?;
            tokens.push(ExprToken::Num(value));
            continue;
        }

        // Octal: @777 (Motorola form, accepted by the reference assembler)
        if ch == '@' && i + 1 < chars.len() && chars[i + 1].is_digit(8) {
            let start = i + 1;
            i += 1;
            while i < chars.len() && chars[i].is_digit(8) {
                i += 1;
            }
            let oct_str: String = chars[start..i].iter().collect();
            let value = i64::from_str_radix(&oct_str, 8)
                .map_err(|_| format!("invalid octal: @{}", oct_str))?;
            tokens.push(ExprToken::Num(value));
            continue;
        }

        // Number
        if ch.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let num_str: String = chars[start..i].iter().collect();
            let value: i64 = num_str
                .parse()
                .map_err(|_| format!("invalid number: {}", num_str))?;
            tokens.push(ExprToken::Num(value));
            continue;
        }

        // Identifier or keyword. A leading '.' starts a local label
        // (`.loop`), which the symbol table resolves against the enclosing
        // global label — but only when a name character follows, so that
        // a bare '.' still falls through to the operator handling below.
        if ch.is_alphabetic()
            || ch == '_'
            || (ch == '.'
                && chars
                    .get(i + 1)
                    .is_some_and(|c| c.is_alphanumeric() || *c == '_'))
        {
            let start = i;
            i += 1; // consume the first character, which may be the '.'
            while i < chars.len()
                && (chars[i].is_alphanumeric()
                    || chars[i] == '_'
                    || chars[i] == '$'
                    || chars[i] == '.')
            {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            tokens.push(ExprToken::Ident(ident));
            continue;
        }

        // Multi-char operators
        if ch == '<' && i + 1 < chars.len() && chars[i + 1] == '<' {
            tokens.push(ExprToken::Op("<<".to_string()));
            i += 2;
            continue;
        }
        if ch == '>' && i + 1 < chars.len() && chars[i + 1] == '>' {
            tokens.push(ExprToken::Op(">>".to_string()));
            i += 2;
            continue;
        }
        if ch == '<' && i + 1 < chars.len() && chars[i + 1] == '=' {
            tokens.push(ExprToken::Op("<=".to_string()));
            i += 2;
            continue;
        }
        if ch == '>' && i + 1 < chars.len() && chars[i + 1] == '=' {
            tokens.push(ExprToken::Op(">=".to_string()));
            i += 2;
            continue;
        }
        if ch == '=' && i + 1 < chars.len() && chars[i + 1] == '=' {
            tokens.push(ExprToken::Op("==".to_string()));
            i += 2;
            continue;
        }
        if ch == '<' && i + 1 < chars.len() && chars[i + 1] == '>' {
            tokens.push(ExprToken::Op("!=".to_string()));
            i += 2;
            continue;
        }
        if ch == '!' && i + 1 < chars.len() && chars[i + 1] == '=' {
            tokens.push(ExprToken::Op("!=".to_string()));
            i += 2;
            continue;
        }
        if ch == '&' && i + 1 < chars.len() && chars[i + 1] == '&' {
            tokens.push(ExprToken::Op("&&".to_string()));
            i += 2;
            continue;
        }
        if ch == '|' && i + 1 < chars.len() && chars[i + 1] == '|' {
            tokens.push(ExprToken::Op("||".to_string()));
            i += 2;
            continue;
        }

        // '*' as current PC (location counter) when in primary position, i.e.
        // at the start of the expression or right after '(', ',', or another
        // operator -- otherwise it's the multiplication operator.
        if ch == '*' {
            let in_operand_position = matches!(
                tokens.last(),
                Some(ExprToken::Num(_)) | Some(ExprToken::Ident(_)) | Some(ExprToken::RParen)
            );
            if !in_operand_position {
                tokens.push(ExprToken::Num(pc as i64));
                i += 1;
                continue;
            }
        }

        // Single-char operators (exclude ( ) which are handled separately)
        if "+-*/%&|^~=<>!".contains(ch) {
            tokens.push(ExprToken::Op(ch.to_string()));
            i += 1;
            continue;
        }

        // Parentheses
        if ch == '(' {
            tokens.push(ExprToken::LParen);
            i += 1;
            continue;
        }
        if ch == ')' {
            tokens.push(ExprToken::RParen);
            i += 1;
            continue;
        }

        // Comma
        if ch == ',' {
            tokens.push(ExprToken::Comma);
            i += 1;
            continue;
        }

        return Err(format!("unexpected character: '{}'", ch));
    }

    Ok(tokens)
}

/// Recursive descent expression parser with proper precedence.
///
/// Precedence (lowest to highest):
/// ||, &&
/// |, ! (`!` between two operands is bitwise OR; before one it is unary)
/// ^
/// &
/// ==, =, !=, <>, <, <=, >, >=
/// <<, >>
/// +, -
/// *, /, %
/// unary -, ~, !
/// HIGH(), LOW()
/// primary (numbers, identifiers, parenthesized expressions)
fn parse_expr_or(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_and(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
            && op == "||"
        {
            *pos += 1;
            let right = parse_expr_and(tokens, pos, symbols)?;
            left = if left != 0 || right != 0 { 1 } else { 0 };
            continue;
        }
        break;
    }

    Ok(left)
}

fn parse_expr_and(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_bit_or(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
            && op == "&&"
        {
            *pos += 1;
            let right = parse_expr_bit_or(tokens, pos, symbols)?;
            left = if left != 0 && right != 0 { 1 } else { 0 };
            continue;
        }
        break;
    }

    Ok(left)
}

fn parse_expr_bit_or(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_xor(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
            && (op == "|" || op == "!")
        {
            *pos += 1;
            let right = parse_expr_xor(tokens, pos, symbols)?;
            left |= right;
            continue;
        }
        break;
    }

    Ok(left)
}

fn parse_expr_xor(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_bit_and(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
            && op == "^"
        {
            *pos += 1;
            let right = parse_expr_bit_and(tokens, pos, symbols)?;
            left ^= right;
            continue;
        }
        break;
    }

    Ok(left)
}

fn parse_expr_bit_and(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_cmp(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
            && op == "&"
        {
            *pos += 1;
            let right = parse_expr_cmp(tokens, pos, symbols)?;
            left &= right;
            continue;
        }
        break;
    }

    Ok(left)
}

fn parse_expr_cmp(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_shift(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
        {
            match op.as_str() {
                "==" | "=" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left == right { 1 } else { 0 };
                    continue;
                }
                "!=" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left != right { 1 } else { 0 };
                    continue;
                }
                "<=" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left <= right { 1 } else { 0 };
                    continue;
                }
                ">=" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left >= right { 1 } else { 0 };
                    continue;
                }
                "<" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left < right { 1 } else { 0 };
                    continue;
                }
                ">" => {
                    *pos += 1;
                    let right = parse_expr_shift(tokens, pos, symbols)?;
                    left = if left > right { 1 } else { 0 };
                    continue;
                }
                _ => {}
            }
        }
        break;
    }

    Ok(left)
}

fn parse_expr_shift(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_add(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
        {
            match op.as_str() {
                "<<" => {
                    *pos += 1;
                    let right = parse_expr_add(tokens, pos, symbols)?;
                    left = u32::try_from(right)
                        .ok()
                        .and_then(|r| left.checked_shl(r))
                        .ok_or_else(|| format!("shift count {right} out of range"))?;
                    continue;
                }
                ">>" => {
                    *pos += 1;
                    let right = parse_expr_add(tokens, pos, symbols)?;
                    left = u32::try_from(right)
                        .ok()
                        .and_then(|r| left.checked_shr(r))
                        .ok_or_else(|| format!("shift count {right} out of range"))?;
                    continue;
                }
                _ => {}
            }
        }
        break;
    }

    Ok(left)
}

fn parse_expr_add(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_mul(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
        {
            match op.as_str() {
                "+" => {
                    *pos += 1;
                    let right = parse_expr_mul(tokens, pos, symbols)?;
                    left = left.checked_add(right).ok_or_else(overflow)?;
                    continue;
                }
                "-" => {
                    *pos += 1;
                    let right = parse_expr_mul(tokens, pos, symbols)?;
                    left = left.checked_sub(right).ok_or_else(overflow)?;
                    continue;
                }
                _ => {}
            }
        }
        break;
    }

    Ok(left)
}

fn parse_expr_mul(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    let mut left = parse_expr_unary(tokens, pos, symbols)?;

    loop {
        if *pos < tokens.len()
            && let ExprToken::Op(op) = &tokens[*pos]
        {
            match op.as_str() {
                "*" => {
                    *pos += 1;
                    let right = parse_expr_unary(tokens, pos, symbols)?;
                    left = left.checked_mul(right).ok_or_else(overflow)?;
                    continue;
                }
                "/" => {
                    *pos += 1;
                    let right = parse_expr_unary(tokens, pos, symbols)?;
                    if right == 0 {
                        return Err("division by zero".to_string());
                    }
                    left = left.checked_div(right).ok_or_else(overflow)?;
                    continue;
                }
                "%" => {
                    *pos += 1;
                    let right = parse_expr_unary(tokens, pos, symbols)?;
                    if right == 0 {
                        return Err("modulo by zero".to_string());
                    }
                    left = left.checked_rem(right).ok_or_else(overflow)?;
                    continue;
                }
                _ => {}
            }
        }
        break;
    }

    Ok(left)
}

/// One's complement in 32 bits: `~$C0007FFF` is $3FFF8000. Inverting all 64
/// bits would leave a number no longword holds. A value with bit 31 clear
/// stays negative, so that `~5` fits a byte or word as well.
fn complement(value: i64) -> i64 {
    match u32::try_from(value) {
        Ok(v) => i64::from(!(v as i32)),
        Err(_) => !value,
    }
}

fn parse_expr_unary(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    if *pos < tokens.len() {
        if let ExprToken::Op(op) = &tokens[*pos] {
            match op.as_str() {
                "-" => {
                    *pos += 1;
                    let val = parse_expr_unary(tokens, pos, symbols)?;
                    return Ok(-val);
                }
                "~" | "!" => {
                    *pos += 1;
                    let val = parse_expr_unary(tokens, pos, symbols)?;
                    return Ok(complement(val));
                }
                _ => {}
            }
        }

        // HIGH(), LOW() function calls
        if let ExprToken::Ident(name) = &tokens[*pos]
            && (name == "HIGH" || name == "high" || name == "LOW" || name == "low")
        {
            let fname = name.clone();
            *pos += 1;
            // Expect (
            if *pos < tokens.len() && matches!(tokens[*pos], ExprToken::LParen) {
                *pos += 1;
                let val = parse_expr_or(tokens, pos, symbols)?;
                // Expect )
                if *pos < tokens.len() && matches!(tokens[*pos], ExprToken::RParen) {
                    *pos += 1;
                    if fname.to_uppercase() == "HIGH" {
                        return Ok((val >> 8) & 0xFF);
                    } else {
                        return Ok(val & 0xFF);
                    }
                }
            }
            return Err(format!("expected '(' after {}", fname));
        }

        // DEFINED(symbol) - 1 if symbol has a resolved value, 0 otherwise.
        // The argument must be a bare identifier, not a sub-expression, since
        // an undefined symbol would otherwise make evaluation fail.
        if let ExprToken::Ident(name) = &tokens[*pos]
            && (name == "DEFINED" || name == "defined")
        {
            *pos += 1;
            if *pos < tokens.len() && matches!(tokens[*pos], ExprToken::LParen) {
                *pos += 1;
                let sym_name = match tokens.get(*pos) {
                    Some(ExprToken::Ident(sym)) => sym.clone(),
                    _ => return Err("expected symbol name in DEFINED()".to_string()),
                };
                *pos += 1;
                if *pos < tokens.len() && matches!(tokens[*pos], ExprToken::RParen) {
                    *pos += 1;
                    let defined = symbols.get(&sym_name).is_some_and(|e| e.defined);
                    return Ok(if defined { 1 } else { 0 });
                }
                return Err("missing ')' in DEFINED()".to_string());
            }
            return Err("expected '(' after DEFINED".to_string());
        }
    }

    parse_expr_primary(tokens, pos, symbols)
}

fn parse_expr_primary(
    tokens: &[ExprToken],
    pos: &mut usize,
    symbols: &SymbolTable,
) -> Result<i64, String> {
    if *pos >= tokens.len() {
        return Err("unexpected end of expression".to_string());
    }

    match &tokens[*pos] {
        ExprToken::Num(n) => {
            *pos += 1;
            Ok(*n)
        }
        ExprToken::Ident(name) => {
            *pos += 1;
            symbols.resolve_exact(name).map_err(|e| e.message)
        }
        ExprToken::LParen => {
            *pos += 1;
            let val = parse_expr_or(tokens, pos, symbols)?;
            if *pos < tokens.len() && matches!(tokens[*pos], ExprToken::RParen) {
                *pos += 1;
                Ok(val)
            } else {
                Err("missing ')' in expression".to_string())
            }
        }
        _ => Err("unexpected token in expression".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Utility functions
// ---------------------------------------------------------------------------

/// Strip surrounding quotes from a string.
pub fn strip_quotes(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2 {
        let bytes = s.as_bytes();
        if (bytes[0] == b'"' && bytes[s.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[s.len() - 1] == b'\'')
        {
            return &s[1..s.len() - 1];
        }
    }
    s
}

/// Resolve an include file path relative to the source root.
pub fn resolve_include_path(filename: &str, source_root: &Path) -> Result<PathBuf, AsmError> {
    resolve_include_path_in(filename, source_root, &[])
}

/// Like [`resolve_include_path`], but also searches `include_paths` (the
/// `-I` directories) after the source root.
///
/// Amiga sources include the system headers by their logical path
/// (`include 'exec/types.i'`), which only resolves if the directory
/// holding `exec/` is on the search path — hence the need for `-I`.
pub fn resolve_include_path_in(
    filename: &str,
    source_root: &Path,
    include_paths: &[PathBuf],
) -> Result<PathBuf, AsmError> {
    let path = Path::new(filename);

    // If absolute or starts with ./ or ../
    if path.is_absolute() || filename.starts_with("./") || filename.starts_with("../") {
        return Ok(path.to_path_buf());
    }

    // Relative to source root
    let full = source_root.join(filename);
    if full.exists() {
        return Ok(full);
    }

    // Then each -I directory, in the order given.
    for dir in include_paths {
        let candidate = dir.join(filename);
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    // Try as-is (might be in current working directory)
    let cwd_path = PathBuf::from(filename);
    if cwd_path.exists() {
        return Ok(cwd_path);
    }

    // An empty `source_root` is the current directory; printing it as the
    // empty string produced "searched in " with nothing after it.
    let show = |p: &std::path::Path| {
        let s = p.display().to_string();
        if s.is_empty() { ".".to_string() } else { s }
    };
    let mut searched = vec![show(source_root)];
    searched.extend(include_paths.iter().map(|p| show(p)));
    Err(AsmError::new(format!(
        "file not found: '{}' (searched in {})",
        filename,
        searched.join(", ")
    )))
}

/// Parse a string literal with escape sequences.
pub fn parse_string_literal(s: &str) -> Result<String, String> {
    let s = strip_quotes(s);
    let mut result = String::new();
    let mut chars = s.chars();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('r') => result.push('\r'),
                Some('t') => result.push('\t'),
                Some('0') => result.push('\0'),
                Some('\\') => result.push('\\'),
                Some('"') => result.push('"'),
                Some('\'') => result.push('\''),
                Some(c) => {
                    result.push('\\');
                    result.push(c);
                }
                None => return Err("unexpected end of string after backslash".to_string()),
            }
        } else {
            result.push(ch);
        }
    }

    Ok(result)
}

/// Parse DC string argument into bytes.
/// Whether `s` is exactly one quoted literal, e.g. `'abc'` or `"a\"b"`,
/// as opposed to an expression that merely starts with one (`'x'+1`).
pub fn is_string_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&quote) = bytes.first().filter(|&&q| q == b'"' || q == b'\'') else {
        return false;
    };
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            // A doubled quote is an embedded quote character.
            q if q == quote && bytes.get(i + 1) == Some(&quote) => i += 2,
            q if q == quote => return i == bytes.len() - 1,
            _ => i += 1,
        }
    }
    false
}

pub fn parse_dc_string(s: &str) -> Result<Vec<u8>, String> {
    let parsed = parse_string_literal(s)?;
    // A doubled delimiter is one embedded quote: 'it''s' is `it's`.
    let parsed = match s.chars().next() {
        Some(q @ ('\'' | '"')) => parsed.replace(&format!("{q}{q}"), &q.to_string()),
        _ => parsed,
    };
    Ok(source_bytes(&parsed))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_expressions_are_an_error_not_a_stack_overflow() {
        let symbols = SymbolTable::new();
        let nested = format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000));
        let unary = format!("{}1", "-".repeat(60_000));
        for text in [nested, unary] {
            assert!(parse_simple_expr(&text, &symbols, 0).is_err());
        }
        let ok = format!("{}1{}", "(".repeat(64), ")".repeat(64));
        assert_eq!(parse_simple_expr(&ok, &symbols, 0), Ok(1));
        assert_eq!(parse_simple_expr("1--1", &symbols, 0), Ok(2));
    }

    #[test]
    fn test_strip_quotes() {
        assert_eq!(strip_quotes("\"hello\""), "hello");
        assert_eq!(strip_quotes("'hello'"), "hello");
        assert_eq!(strip_quotes("hello"), "hello");
        assert_eq!(strip_quotes("\"$1234\""), "$1234");
    }

    #[test]
    fn test_parse_string_literal() {
        assert_eq!(parse_string_literal("\"hello\"").unwrap(), "hello");
        assert_eq!(
            parse_string_literal("\"hello\\nworld\"").unwrap(),
            "hello\nworld"
        );
        assert_eq!(parse_string_literal("\"tab\\there\"").unwrap(), "tab\there");
    }

    #[test]
    fn test_parse_dc_string() {
        assert_eq!(parse_dc_string("\"hello\"").unwrap(), b"hello");
        assert_eq!(parse_dc_string("\"A\"").unwrap(), b"A");
    }

    /// Regression guard for consolidating expression evaluation onto this
    /// module (4.6): the AST evaluator previously also present in
    /// `m68k-core::expr` originally recursed through a generic `impl Fn`
    /// parameter, which blew Rust's monomorphization recursion limit on
    /// deeply nested expressions (each recursive call instantiated a new
    /// concrete closure-reference type). This parser's recursion is a
    /// fixed chain of concrete (non-generic) functions taking `&SymbolTable`
    /// directly, so it doesn't have that failure mode — this locks that in
    /// with an expression deep enough to have triggered it under the old
    /// design.
    #[test]
    fn test_deeply_nested_expression_does_not_hit_recursion_limit() {
        let symbols = SymbolTable::new();
        let expr = "1".to_string() + &"+1".repeat(200);
        let result = parse_simple_expr(&expr, &symbols, 0);
        assert_eq!(result, Ok(201));
    }

    #[test]
    fn test_parse_simple_expr_number() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("42", &symbols, 0).unwrap(), 42);
        assert_eq!(parse_simple_expr("$FF", &symbols, 0).unwrap(), 255);
        assert_eq!(parse_simple_expr("%1010", &symbols, 0).unwrap(), 10);
        assert_eq!(parse_simple_expr("0xDEAD", &symbols, 0).unwrap(), 0xDEAD);
    }

    #[test]
    fn test_parse_simple_expr_current_pc() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("$", &symbols, 0x1000).unwrap(), 0x1000);
        assert_eq!(
            parse_simple_expr("$ + 4", &symbols, 0x2000).unwrap(),
            0x2004
        );
        assert_eq!(
            parse_simple_expr("$ - $100", &symbols, 0x1200).unwrap(),
            0x1100
        );
        assert_eq!(parse_simple_expr("$ * 2", &symbols, 0x100).unwrap(), 0x200);
    }

    #[test]
    fn test_parse_simple_expr_star_current_pc() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("*", &symbols, 0x1000).unwrap(), 0x1000);
        assert_eq!(parse_simple_expr("*+4", &symbols, 0x2000).unwrap(), 0x2004);
        assert_eq!(
            parse_simple_expr("(*+2)*2", &symbols, 0x1000).unwrap(),
            0x2004
        );
        // '*' after an operand is still multiplication.
        assert_eq!(parse_simple_expr("3*4", &symbols, 0).unwrap(), 12);
        assert_eq!(parse_simple_expr("(1+1)*4", &symbols, 0).unwrap(), 8);
    }

    #[test]
    fn test_parse_simple_expr_defined() {
        let mut symbols = SymbolTable::new();
        symbols.define("FOO", 42, None).unwrap();
        symbols.declare("FORWARD_ONLY", None);

        assert_eq!(parse_simple_expr("DEFINED(FOO)", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("defined(foo)", &symbols, 0).unwrap(), 0);
        assert_eq!(
            parse_simple_expr("DEFINED(NOT_A_SYMBOL)", &symbols, 0).unwrap(),
            0
        );
        // Declared but not yet given a value (forward reference) is not "defined".
        assert_eq!(
            parse_simple_expr("DEFINED(FORWARD_ONLY)", &symbols, 0).unwrap(),
            0
        );
        assert_eq!(
            parse_simple_expr("DEFINED(FOO) + DEFINED(NOT_A_SYMBOL)", &symbols, 0).unwrap(),
            1
        );
    }

    #[test]
    fn test_parse_simple_expr_arithmetic() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("1 + 2", &symbols, 0).unwrap(), 3);
        assert_eq!(parse_simple_expr("10 - 3", &symbols, 0).unwrap(), 7);
        assert_eq!(parse_simple_expr("4 * 5", &symbols, 0).unwrap(), 20);
        assert_eq!(parse_simple_expr("20 / 4", &symbols, 0).unwrap(), 5);
    }

    #[test]
    fn test_parse_simple_expr_bitwise() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("0xF0 & 0x0F", &symbols, 0).unwrap(), 0);
        assert_eq!(parse_simple_expr("0xF0 | 0x0F", &symbols, 0).unwrap(), 0xFF);
        assert_eq!(parse_simple_expr("0xFF ^ 0x0F", &symbols, 0).unwrap(), 0xF0);
        assert_eq!(parse_simple_expr("~0", &symbols, 0).unwrap(), -1);
    }

    #[test]
    fn test_parse_simple_expr_shift() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("1 << 8", &symbols, 0).unwrap(), 256);
        assert_eq!(parse_simple_expr("256 >> 4", &symbols, 0).unwrap(), 16);
    }

    #[test]
    fn test_parse_simple_expr_high_low() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("HIGH($1234)", &symbols, 0).unwrap(), 0x12);
        assert_eq!(parse_simple_expr("LOW($1234)", &symbols, 0).unwrap(), 0x34);
    }

    #[test]
    fn test_parse_simple_expr_precedence() {
        let symbols = SymbolTable::new();
        // * before +
        assert_eq!(parse_simple_expr("2 + 3 * 4", &symbols, 0).unwrap(), 14);
        // << before |
        assert_eq!(
            parse_simple_expr("1 << 4 | 0xF", &symbols, 0).unwrap(),
            0x1F
        );
    }

    #[test]
    fn test_parse_simple_expr_parentheses() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("(2 + 3) * 4", &symbols, 0).unwrap(), 20);
        assert_eq!(parse_simple_expr("((1 + 2) * 3)", &symbols, 0).unwrap(), 9);
    }

    #[test]
    fn test_parse_simple_expr_symbols() {
        let mut symbols = SymbolTable::new();
        symbols.define("BASE", 0x1000, Some(1)).unwrap();
        symbols.define("OFFSET", 0x10, Some(2)).unwrap();
        assert_eq!(
            parse_simple_expr("BASE + OFFSET", &symbols, 0).unwrap(),
            0x1010
        );
    }

    #[test]
    fn test_parse_simple_expr_unary_minus() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("-42", &symbols, 0).unwrap(), -42);
        assert_eq!(parse_simple_expr("-$10", &symbols, 0).unwrap(), -16);
    }

    #[test]
    fn test_section_kind_from_name() {
        assert_eq!(SectionKind::from_name("text"), SectionKind::Text);
        assert_eq!(SectionKind::from_name("CODE"), SectionKind::Text);
        assert_eq!(SectionKind::from_name("data"), SectionKind::Data);
        assert_eq!(SectionKind::from_name("bss"), SectionKind::Bss);
        assert_eq!(
            SectionKind::from_name("mysection"),
            SectionKind::Named("mysection".to_string())
        );
    }

    #[test]
    fn test_handle_even() {
        // One pad byte reaches the next word boundary, not two.
        assert_eq!(handle_even_pass1(0x1001).bytes_emitted, 1);
        assert_eq!(handle_even_pass1(0x1000).bytes_emitted, 0);
        assert_eq!(handle_even_pass1(0x1002).bytes_emitted, 0);
    }

    /// The argument is a bit count: `ALIGN 2` reaches a 4-byte boundary,
    /// `ALIGN 4` a 16-byte one. Each case below is the reference
    /// assembler's measured output for that count and PC.
    #[test]
    fn test_handle_align_pass1() {
        let symbols = SymbolTable::new();
        let pad = |arg: &str, pc: u32| {
            handle_align_pass1(&[arg.to_string()], &symbols, pc, 1)
                .unwrap()
                .bytes_emitted
        };

        // ALIGN 2 -> 4-byte boundary.
        assert_eq!(pad("2", 0x1000), 0);
        assert_eq!(pad("2", 0x1001), 3);
        assert_eq!(pad("2", 0x1002), 2);

        // ALIGN 4 -> 16-byte boundary, the spelling most real sources use.
        assert_eq!(pad("4", 0x1000), 0);
        assert_eq!(pad("4", 0x1001), 15);
        assert_eq!(pad("4", 0x1002), 14);

        // An odd bit count is legal and is not a power-of-two question.
        assert_eq!(pad("3", 0x1001), 7);

        // ALIGN 0 aligns to 2^0 = 1, so it never pads. `align 0,4` in the
        // Shrinkler headers relies on exactly this.
        assert_eq!(pad("0", 0x1001), 0);
    }

    /// The second operand is accepted and ignored — the reference assembler
    /// ignores it too, so it is not a fill value despite looking like one.
    #[test]
    fn test_handle_align_second_operand_is_ignored() {
        let symbols = SymbolTable::new();
        let two_arg = handle_align_pass1(&["0".to_string(), "4".to_string()], &symbols, 0x1001, 1)
            .unwrap()
            .bytes_emitted;
        assert_eq!(two_arg, 0);
    }

    #[test]
    fn test_handle_align_rejects_out_of_range_bit_count() {
        let symbols = SymbolTable::new();
        assert!(handle_align_pass1(&["32".to_string()], &symbols, 0x1000, 1).is_err());
        assert!(handle_align_pass1(&["-1".to_string()], &symbols, 0x1000, 1).is_err());
    }

    #[test]
    fn test_handle_org() {
        let symbols = SymbolTable::new();
        let result = handle_org(&["$2000".to_string()], &symbols, 0x1000, 1).unwrap();
        assert!(result.pc_changed);
        assert_eq!(result.new_pc, Some(0x2000));
    }

    #[test]
    fn test_section_manager() {
        let mut mgr = SectionManager::new(0x1000);
        assert_eq!(mgr.current_pc(), 0x1000);

        mgr.switch_section(SectionKind::Data);
        assert_eq!(mgr.current_pc(), 0x1000);

        mgr.set_current_pc(0x3000);
        assert_eq!(mgr.current_pc(), 0x3000);

        mgr.switch_section(SectionKind::Text);
        assert_eq!(mgr.current_pc(), 0x1000); // Text section unchanged
    }

    #[test]
    fn test_expression_comparison() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("5 > 3", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("3 > 5", &symbols, 0).unwrap(), 0);
        assert_eq!(parse_simple_expr("5 >= 5", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("5 == 5", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("5 != 3", &symbols, 0).unwrap(), 1);
    }

    #[test]
    fn test_expression_logical_and_or() {
        let symbols = SymbolTable::new();
        assert_eq!(parse_simple_expr("1 && 1", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("1 && 0", &symbols, 0).unwrap(), 0);
        assert_eq!(parse_simple_expr("0 || 1", &symbols, 0).unwrap(), 1);
        assert_eq!(parse_simple_expr("0 || 0", &symbols, 0).unwrap(), 0);
    }
}
