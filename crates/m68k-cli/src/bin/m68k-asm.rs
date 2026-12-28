use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;

use clap::{Parser, ValueEnum};
use m68k_asm::amiga_hunk_writer::{LineOf, generate_relocatable_hunk_exe};
use m68k_asm::assembler::{AssembledInstruction, Assembler};
use m68k_asm::atari_prg_writer::generate_prg;
use m68k_asm::directives::{SectionKind, decode_source};
use m68k_asm::ieee695::generate_ieee695_sections;
use m68k_asm::output::{
    MAX_IMAGE_SIZE, MEGADRIVE_CHECKSUM_OFFSET, OutputFormat, apply_megadrive_checksum,
    apply_word_sum, binary_span, first_overlap, generate_binary_from, generate_elf_sections,
    generate_intel_hex, generate_srecord, next_power_of_two, pad_image,
};
use m68k_core::addressing::InstructionStream;
use m68k_core::cpu_gate::MinCpu;
use m68k_core::cycles::{Timing, instruction_timing};
use m68k_core::tokens::split_line;
use m68k_disasm::decoder::{DecodeResult, decode_next};

#[derive(Parser, Debug)]
#[command(name = "m68k-asm", version)]
#[command(about = "Motorola 68000 assembler", long_about = None)]
struct Args {
    /// Input assembly source file (use `-` to read from stdin)
    input: PathBuf,

    /// Further source files, linked with the first into one image
    /// (`--syntax gas` only)
    #[arg(value_name = "MORE")]
    more_inputs: Vec<PathBuf>,

    /// Source syntax: `motorola` (default), or `gas` for GNU as syntax as
    /// GCC emits it, where every input file is assembled and linked into
    /// one flat binary image (text, read-only data, data; BSS not
    /// stored) that `.reloc_table` can end with a fixup table
    #[arg(long, value_enum, default_value = "motorola")]
    syntax: SyntaxArg,

    /// Output file (use `-` for stdout; default: input with
    /// .bin/.srec/.hex extension)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Output format
    #[arg(short, long, value_enum, default_value = "binary")]
    format: OutputFormatArg,

    /// Origin address (hex, e.g. $1000 or 0x1000)
    #[arg(long, default_value = "0")]
    origin: String,

    /// CPU target
    #[arg(short, long, default_value = "68000")]
    cpu: String,

    /// Accept 68881/68882 instructions on a 68000 or 68010 as well, for a
    /// system that emulates them through the line-F trap. Everything else
    /// (addressing modes, branches) stays that of --cpu; from the 68020 on
    /// they are accepted without this option
    #[arg(long)]
    fpu: bool,

    /// Add a directory to the INCLUDE search path (repeatable), e.g.
    /// `-I /path/to/Include` for the Amiga system headers
    #[arg(short = 'I', long = "include", value_name = "DIR")]
    include_paths: Vec<PathBuf>,

    /// Enable size-changing optimizations: an absolute address that fits
    /// in 16 bits becomes absolute-short, an unsuffixed branch in range
    /// the 8-bit form, a JSR/JMP to a label in reach BSR/BRA, an LEA/PEA
    /// of such a label the (d16,PC) form. Off by default, so output
    /// matches assemblers running without optimization; an explicit size
    /// suffix always wins
    #[arg(long)]
    optimize: bool,

    /// Add source line debug info (`LINE` debug hunks) to a hunk
    /// executable, for source-level debugging.
    #[arg(long)]
    linedebug: bool,

    /// S-Record header name (used with -f srecord)
    #[arg(long, default_value = "m68k-asm")]
    srec_name: String,

    /// Generate listing file
    #[arg(short, long)]
    listing: Option<PathBuf>,

    /// Export symbol table to file
    #[arg(long)]
    sym: Option<PathBuf>,

    /// Export memory map to file
    #[arg(long)]
    map: Option<PathBuf>,

    /// Treat warnings as errors: any warning fails the run and no output
    /// is written
    #[arg(long = "Werror")]
    werror: bool,

    /// Check every routine's stack use: a return or a jump to another
    /// routine with the stack pointer off its entry level, two paths
    /// reaching a line with different stack heights, or a point from
    /// which the stack height cannot be followed, is an error
    #[arg(long)]
    stack_check: bool,

    /// Write a report of the maximum stack depth of every routine,
    /// including everything it calls; recursion is marked unbounded unless
    /// RECURSES declares its depth, and an unknown callee makes the figure
    /// a lower bound
    #[arg(long, value_name = "FILE")]
    stack_report: Option<PathBuf>,

    /// Warn about TST/CMP/BTST whose condition codes every following path
    /// overwrites before any instruction reads them
    #[arg(long)]
    flag_check: bool,

    /// Write a make dependency file: the output depends on the source
    /// and every INCLUDE/INCBIN file, each also listed as an empty rule
    /// so a deleted file does not break the build (like `gcc -MD -MP`)
    #[arg(long, value_name = "FILE")]
    depfile: Option<PathBuf>,

    /// Pad a binary image to this size (hex with `$`/`0x` or decimal, with
    /// an optional `K` or `M` unit), or to the next power of two with `pow2`, the way a cartridge or EPROM
    /// image fills its chip. Binary output only
    #[arg(long, value_name = "SIZE|pow2")]
    pad: Option<String>,

    /// The byte `--pad` fills with (default `$FF`, the state of an erased
    /// EPROM)
    #[arg(long, value_name = "BYTE", default_value = "$FF")]
    fill: String,

    /// Write a cartridge checksum into the binary image after padding:
    /// `megadrive` sums the words from offset $200 to the end into the
    /// header word at $18E, which the console verifies at start-up
    #[arg(long, value_name = "SYSTEM", value_enum)]
    checksum: Option<ChecksumArg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum SyntaxArg {
    Motorola,
    Gas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ChecksumArg {
    Megadrive,
}

/// Pads a binary image and writes its cartridge checksum as `--pad`,
/// `--fill` and `--checksum` ask. Padding comes first so the checksum
/// covers the filler the console will read as well. The sum of a `WORDSUM`
/// field at offset `wordsum` is written by the caller, after all of this;
/// until then the field counts as 0.
fn finish_rom_image(
    bytes: &mut Vec<u8>,
    args: &Args,
    wordsum: Option<usize>,
) -> Result<(), String> {
    if let Some(at) = wordsum {
        if args.checksum == Some(ChecksumArg::Megadrive)
            && at < MEGADRIVE_CHECKSUM_OFFSET + 2
            && MEGADRIVE_CHECKSUM_OFFSET < at + 4
        {
            return Err(format!(
                "--checksum megadrive writes to ${MEGADRIVE_CHECKSUM_OFFSET:X}, \
                 inside the WORDSUM field at ${at:X}"
            ));
        }
        if let Some(field) = bytes.get_mut(at..at + 4) {
            field.fill(0);
        }
    }
    if let Some(size) = &args.pad {
        let fill = parse_number(&args.fill)
            .ok()
            .and_then(|v| u8::try_from(v).ok())
            .ok_or_else(|| format!("--fill: expected a byte value, got '{}'", args.fill))?;
        let size = if size.eq_ignore_ascii_case("pow2") {
            next_power_of_two(bytes.len())
        } else {
            let n = parse_number(size).map_err(|e| format!("--pad: {e}"))?;
            usize::try_from(n)
                .ok()
                .filter(|&n| n as u64 <= MAX_IMAGE_SIZE)
                .ok_or_else(|| format!("--pad: {n} is not between 0 and {MAX_IMAGE_SIZE}"))?
        };
        // A ROM image that does not fit the device it was padded for must
        // fail here, not on the programmer.
        if bytes.len() > size {
            return Err(format!(
                "--pad: the image is {} bytes, larger than {size}",
                bytes.len()
            ));
        }
        pad_image(bytes, size, fill);
    }
    match args.checksum {
        Some(ChecksumArg::Megadrive) => {
            apply_megadrive_checksum(bytes).map_err(|e| format!("--checksum megadrive: {e}"))
        }
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormatArg {
    Binary,
    Srecord,
    IntelHex,
    Elf,
    Ieee695,
    HunkExe,
    Prg,
}

impl From<OutputFormatArg> for OutputFormat {
    fn from(val: OutputFormatArg) -> Self {
        match val {
            OutputFormatArg::Binary => OutputFormat::Binary,
            OutputFormatArg::Srecord => OutputFormat::SRecord,
            OutputFormatArg::IntelHex => OutputFormat::IntelHex,
            OutputFormatArg::Elf => OutputFormat::Elf,
            OutputFormatArg::Ieee695 => OutputFormat::Ieee695,
            // HunkExe and Prg have no OutputFormat counterpart — they are
            // written directly by their own writers, bypassing OutputFormat
            // entirely (same as Elf/Ieee695 already do in `run()`'s match).
            OutputFormatArg::HunkExe | OutputFormatArg::Prg => OutputFormat::Elf,
        }
    }
}

/// Parses a number as `--origin`, `--pad` and `--fill` take it: hex with
/// `$` or `0x`, otherwise decimal, with an optional `K` or `M` unit
/// (`512K`, `$80000`, `4M`).
fn parse_number(s: &str) -> Result<u32, String> {
    let s = s.trim();
    let (digits, unit) = match s.char_indices().last() {
        Some((i, 'k' | 'K')) => (&s[..i], 1024),
        Some((i, 'm' | 'M')) => (&s[..i], 1024 * 1024),
        _ => (s, 1),
    };
    let value = if let Some(hex) = digits.strip_prefix('$') {
        u32::from_str_radix(hex, 16)
    } else if let Some(hex) = digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        digits.parse::<u32>()
    }
    .map_err(|e| format!("invalid number '{}': {}", s, e))?;
    value
        .checked_mul(unit)
        .ok_or_else(|| format!("invalid number '{}': does not fit in 32 bits", s))
}

/// `-` means stdin/stdout, as documented in the README. Everything else is a
/// filesystem path — including `./-`, which is the escape hatch for a file
/// literally named `-`.
fn is_dash(p: &Path) -> bool {
    p.as_os_str() == "-"
}

/// Writes generated output to a file, or to stdout when the path is `-`.
/// Binary formats go out as raw bytes, so stdout must not be line-buffered
/// text here.
fn write_output(path: &Path, data: &[u8]) -> Result<(), String> {
    if is_dash(path) {
        use std::io::Write;
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        lock.write_all(data)
            .and_then(|()| lock.flush())
            .map_err(|e| format!("cannot write to stdout: {}", e))
    } else {
        fs::write(path, data).map_err(|e| format!("cannot write '{}': {}", path.display(), e))
    }
}

/// Quote a path for a make rule: a space or `#` would end the name or
/// start a comment, a `$` would start a variable reference.
fn make_escape(path: &Path) -> String {
    let mut out = String::new();
    // GNU make reads `/` on every platform; a Windows backslash would be
    // an escape character in a rule.
    for c in path.to_string_lossy().replace('\\', "/").chars() {
        match c {
            ' ' | '#' => {
                out.push('\\');
                out.push(c);
            }
            '$' => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out
}

/// `source` is `None` when it came from stdin. It gets no empty rule of
/// its own: without it there is nothing to build anyway.
fn depfile_contents(target: &Path, source: Option<&Path>, deps: &[PathBuf]) -> String {
    let mut out = format!("{}:", make_escape(target));
    for dep in source.into_iter().chain(deps.iter().map(PathBuf::as_path)) {
        out.push_str(" \\\n  ");
        out.push_str(&make_escape(dep));
    }
    out.push('\n');
    for dep in deps {
        out.push_str(&format!("\n{}:\n", make_escape(dep)));
    }
    out
}

/// Timing of an emitted instruction. It follows the encoded words, not the
/// source text: those say which size a displacement got, and what
/// `--optimize` made of the line.
fn encoded_timing(instr: &AssembledInstruction, cpu: MinCpu, source: &str) -> Option<Timing> {
    let bytes: Vec<u8> = instr.words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let len = bytes.len();
    let mut stream = InstructionStream::new(&bytes, instr.pc);
    let text = match decode_next(&mut stream, cpu.name()) {
        Ok((_, DecodeResult::Instruction(decoded))) if decoded.raw_bytes.len() == len => {
            format!("\t{}", decoded.format(&HashMap::new()))
        }
        _ => source.to_string(),
    };
    let (_, mnemonic, size, operands) = split_line(&text);
    instruction_timing(cpu, &mnemonic, &size, &operands)
}

/// A mnemonic that is an instruction, as opposed to data or a directive,
/// so a missing timing is worth counting.
fn is_timed_instruction(mnemonic: &str) -> bool {
    !mnemonic.is_empty() && mnemonic != "wordsum" && !m68k_core::tokens::is_directive(mnemonic)
}

/// One line per routine: name, address, depth, balance, then notes.
fn stack_report_text(asm: &Assembler) -> String {
    let reports = asm.stack_analysis();
    let width = reports
        .iter()
        .map(|r| r.name.len())
        .max()
        .unwrap_or(7)
        .max(7);
    let mut out = format!(
        "{:<width$}  {:<8}  {:<16}  balance\n",
        "routine", "address", "depth"
    );
    for r in &reports {
        let balance = match r.balanced {
            Some(true) => "ok",
            Some(false) => "MISMATCH",
            None => "n/a",
        };
        out.push_str(&format!(
            "{:<width$}  ${:06X}  {:<16}  {balance}\n",
            r.name,
            r.pc,
            r.depth.to_string()
        ));
        for (line, p) in &r.problems {
            let diag =
                asm.locate_diagnostic(m68k_core::errors::Diagnostic::error(p.clone(), Some(*line)));
            let where_ = match diag.line_no {
                Some(l) if !diag.filename.is_empty() => format!("{}:{l}", diag.filename),
                Some(l) => format!("line {l}"),
                None => String::new(),
            };
            out.push_str(&format!("{:width$}    {where_}: {p}\n", ""));
        }
        for n in &r.notes {
            out.push_str(&format!("{:width$}    {n}\n", ""));
        }
    }
    out
}

fn output_display(path: &Path) -> String {
    if is_dash(path) {
        "<stdout>".to_string()
    } else {
        path.display().to_string()
    }
}

/// `--syntax gas`: every input assembled and linked into one binary
/// image. The options that describe a single Motorola-syntax source
/// (listings, analyses, other formats) do not apply; `--sym` and `--map`
/// describe the linked image.
fn run_gas(args: &Args) -> Result<(), String> {
    let unsupported = [
        (
            args.format != OutputFormatArg::Binary,
            "--format other than binary",
        ),
        (!args.include_paths.is_empty(), "-I"),
        (args.optimize, "--optimize"),
        (args.linedebug, "--linedebug"),
        (args.listing.is_some(), "--listing"),
        (args.stack_check, "--stack-check"),
        (args.stack_report.is_some(), "--stack-report"),
        (args.flag_check, "--flag-check"),
        (args.depfile.is_some(), "--depfile"),
    ];
    if let Some((_, name)) = unsupported.iter().find(|(set, _)| *set) {
        return Err(format!("{name} is not supported with --syntax gas"));
    }
    let origin = parse_number(&args.origin).map_err(|e| format!("--origin: {e}"))?;
    let mut files = Vec::new();
    for path in std::iter::once(&args.input).chain(&args.more_inputs) {
        let name = path.to_string_lossy().to_string();
        let text = if is_dash(path) {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("<stdin>: cannot read: {e}"))?;
            buf
        } else {
            fs::read_to_string(path).map_err(|e| format!("{name}: cannot read: {e}"))?
        };
        files.push(m68k_asm::gas::SourceFile { name, text });
    }
    let image = m68k_asm::gas::assemble(&files, &args.cpu, args.fpu, origin).map_err(|errors| {
        for e in &errors {
            eprintln!("{e}");
        }
        format!("{} error(s), no output written", errors.len())
    })?;
    let output_path = match &args.output {
        Some(p) => p.clone(),
        None if is_dash(&args.input) => {
            return Err("reading source from stdin requires an explicit -o/--output".into());
        }
        None => args.input.with_extension("bin"),
    };
    let sources: Vec<&Path> = std::iter::once(&args.input)
        .chain(&args.more_inputs)
        .filter(|path| !is_dash(path))
        .map(|path| path.as_path())
        .collect();
    check_outputs(args, &output_path, &sources)?;
    if let Some(path) = &args.sym {
        fs::write(path, gas_symbol_table(&image.symbols))
            .map_err(|e| format!("cannot write symbol table '{}': {}", path.display(), e))?;
        eprintln!("Symbol table written -> {}", path.display());
    }
    if let Some(path) = &args.map {
        fs::write(path, gas_memory_map(&image))
            .map_err(|e| format!("cannot write memory map '{}': {}", path.display(), e))?;
        eprintln!("Memory map written -> {}", path.display());
    }
    let mut bytes = image.image;
    let wordsum = image.wordsum.map(|at| at as usize);
    finish_rom_image(&mut bytes, args, wordsum)?;
    if let Some(at) = wordsum {
        apply_word_sum(&mut bytes, at).map_err(|e| format!(".wordsum: {e}"))?;
    }
    write_output(&output_path, &bytes)
}

/// The `--sym` file of a GAS link, in the format of the Motorola mode. A
/// file-local (`static`) symbol whose name another symbol also has is
/// written `file:name`, with the file's name without its directory.
fn gas_symbol_table(symbols: &[m68k_asm::gas::GasSymbol]) -> String {
    let mut count: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for sym in symbols {
        *count.entry(&sym.name).or_default() += 1;
    }
    let mut rows: Vec<(String, u32)> = symbols
        .iter()
        .map(|sym| {
            let name = match &sym.file {
                Some(file) if count[sym.name.as_str()] > 1 => {
                    let base = Path::new(file)
                        .file_name()
                        .map_or_else(|| file.clone(), |b| b.to_string_lossy().into_owned());
                    format!("{base}:{}", sym.name)
                }
                _ => sym.name.clone(),
            };
            (name, sym.address)
        })
        .collect();
    rows.sort_by_cached_key(|(name, addr)| (name.to_lowercase(), name.clone(), *addr));
    let mut out = String::from("; Symbol table (GNU as syntax, linked image)\n\n");
    for (name, addr) in rows {
        out.push_str(&format!("{name:<20} = ${addr:06X}\n"));
    }
    out
}

/// The `--map` file of a GAS link: every non-empty input section with
/// its place in the image, in address order.
fn gas_memory_map(image: &m68k_asm::gas::GasImage) -> String {
    let mut out = String::from("; Memory map (GNU as syntax, linked image)\n\n");
    for sec in &image.sections {
        out.push_str(&format!(
            "${:06X}-${:06X}  {:>6} bytes  {}  {}\n",
            sec.start,
            sec.start + sec.size - 1,
            sec.size,
            sec.file.as_deref().unwrap_or("-"),
            sec.name
        ));
    }
    out.push_str(&format!(
        "\nImage end ${:06X}, BSS ${:06X}-${:06X}\n",
        image.image_end, image.bss_start, image.bss_end
    ));
    out
}

/// Where the assembled file goes: `-o`, or the input's name with the
/// extension of the format.
fn output_path(args: &Args) -> Result<PathBuf, String> {
    if let Some(path) = &args.output {
        return Ok(path.clone());
    }
    if is_dash(&args.input) {
        return Err(
            "reading source from stdin requires an explicit -o/--output (use `-o -` for stdout)"
                .into(),
        );
    }
    Ok(args.input.with_extension(match args.format {
        OutputFormatArg::Binary => "bin",
        OutputFormatArg::Srecord => "srec",
        OutputFormatArg::IntelHex => "hex",
        OutputFormatArg::Elf => "o",
        OutputFormatArg::Ieee695 => "ieee",
        OutputFormatArg::HunkExe => "",
        OutputFormatArg::Prg => "prg",
    }))
}

/// Refuse to write over a file that was read, or two outputs into one file.
fn check_outputs(args: &Args, output: &Path, sources: &[&Path]) -> Result<(), String> {
    let extra = [
        &args.listing,
        &args.sym,
        &args.map,
        &args.depfile,
        &args.stack_report,
    ];
    let outputs: Vec<&Path> = std::iter::once(output)
        .chain(extra.into_iter().flatten().map(|p| p.as_path()))
        .filter(|p| !is_dash(p))
        .collect();
    for (i, path) in outputs.iter().enumerate() {
        if sources.iter().any(|source| same_file(source, path)) {
            return Err(format!(
                "output '{}' is a source file; choose another name",
                path.display()
            ));
        }
        // A device such as /dev/null takes any number of outputs.
        let is_device = fs::metadata(path).is_ok_and(|m| !m.is_file());
        let same = |other: &&Path| *other == *path || same_file(other, path);
        if !is_device && outputs[..i].iter().any(same) {
            return Err(format!(
                "'{}' is named for two outputs; choose another name",
                path.display()
            ));
        }
    }
    Ok(())
}

/// A section that only reserves space, at addresses other sections put code
/// or data at, with the first of those addresses.
fn reserved_over_code(asm: &Assembler) -> Option<(String, u32)> {
    asm.sections.iter_sections().find_map(|(kind, section)| {
        let (from, to) = section
            .reserved
            .filter(|_| section.instructions.is_empty())?;
        let shared = asm
            .code
            .iter()
            .filter(|i| i.size_bytes() > 0 && i.pc < to && i.pc + i.size_bytes() as u32 > from)
            .map(|i| i.pc.max(from))
            .min()?;
        Some((kind.name().to_string(), shared))
    })
}

/// Check that a format made of sections has some and can hold them.
/// `stores_bss`: the format writes reserved space out.
fn check_sections(asm: &Assembler, stores_bss: bool) -> Result<(), String> {
    let mut any = false;
    for (kind, section) in asm.sections.iter_sections() {
        any |= !section.is_empty();
        let size = section.reserved_size() as u64;
        if size > MAX_IMAGE_SIZE && (stores_bss || !section.instructions.is_empty()) {
            return Err(format!(
                "section {} would be {size} bytes (limit {MAX_IMAGE_SIZE} bytes) \
                 — check for a large gap between ORG-separated blocks",
                kind.name()
            ));
        }
    }
    match any {
        true => Ok(()),
        false => Err("no code generated".into()),
    }
}

fn run(args: Args) -> Result<(), String> {
    m68k_core::cpu_gate::validate_cpu_name(&args.cpu)?;
    if args.syntax == SyntaxArg::Gas {
        return run_gas(&args);
    }
    if !args.more_inputs.is_empty() {
        return Err("several input files need --syntax gas".into());
    }
    let origin = parse_number(&args.origin).map_err(|e| format!("--origin: {e}"))?;
    let reading_stdin = is_dash(&args.input);
    let input_name = if reading_stdin {
        "<stdin>".to_string()
    } else {
        args.input.to_string_lossy().to_string()
    };

    // Read source file (or stdin for `-`)
    let source = if reading_stdin {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| format!("{}: cannot read: {}", input_name, e))?;
        decode_source(buf)
    } else {
        fs::read(&args.input)
            .map(decode_source)
            .map_err(|e| format!("{}: cannot read: {}", input_name, e))?
    };

    // Assemble. The hunk writer assembles again with sections moved, so the
    // setup lives in one place.
    let new_assembler = |origin: u32| {
        let mut asm = Assembler::new(origin);
        asm.set_cpu(&args.cpu);
        asm.set_fpu(args.fpu);
        asm.set_optimize(args.optimize);
        asm.set_relocatable(matches!(
            args.format,
            OutputFormatArg::HunkExe | OutputFormatArg::Prg
        ));
        asm.set_analysis(args.stack_check || args.flag_check || args.stack_report.is_some());
        for dir in &args.include_paths {
            asm.add_include_path(dir.clone());
        }
        // With stdin there is no source directory to resolve relative
        // INCLUDEs against; the current directory (and any -I paths) is all
        // we have.
        if !reading_stdin && let Some(parent) = args.input.parent() {
            asm.set_source_root(parent.to_path_buf());
        }
        asm.errors.filename = input_name.clone();
        asm
    };
    let mut asm = new_assembler(origin);

    let output_path = output_path(&args)?;
    if args.depfile.is_some() && is_dash(&output_path) {
        return Err("--depfile needs an output file to name as the make target, not stdout".into());
    }
    if (args.pad.is_some() || args.checksum.is_some()) && args.format != OutputFormatArg::Binary {
        return Err("--pad and --checksum apply to binary output only (-f binary)".into());
    }

    // Everything the assembler found, located in the file it was written
    // in, in source order. The run fails on any error, or on a warning
    // with --Werror; nothing is written then.
    let result = asm.assemble_bytes(&source);
    // Before anything is written: a source replaced by its own symbol table
    // is lost.
    let sources: Vec<&Path> = std::iter::once(args.input.as_path())
        .filter(|_| !reading_stdin)
        .chain(asm.dependencies.iter().map(|p| p.as_path()))
        .collect();
    check_outputs(&args, &output_path, &sources)?;
    // The analyses read the encoded program, so they only make sense when
    // it assembled; their findings join the other diagnostics.
    if result.is_ok() {
        // Written before any error exit: the report is how a reported
        // problem is looked into.
        if let Some(report_path) = &args.stack_report {
            fs::write(report_path, stack_report_text(&asm)).map_err(|e| {
                format!(
                    "cannot write stack report '{}': {}",
                    report_path.display(),
                    e
                )
            })?;
        }
        if args.stack_check {
            for report in asm.stack_analysis() {
                for (line, problem) in report.problems {
                    asm.errors
                        .error(format!("{}: {problem}", report.name), Some(line));
                }
            }
        }
        if args.flag_check {
            for (line, message) in asm.dead_flag_setters() {
                asm.errors.warning(message, Some(line));
            }
        }
    }
    if result.is_ok()
        && args.format != OutputFormatArg::Binary
        && let Some((_, line)) = asm.wordsum()
    {
        asm.errors.error(
            "WORDSUM applies to binary output only (-f binary)",
            Some(line),
        );
    }
    if matches!(args.format, OutputFormatArg::HunkExe | OutputFormatArg::Prg)
        && let Some(line) = asm.org_line
    {
        asm.errors.warning(
            "ORG in a relocatable file: the loader chooses the addresses, so labels \
             after it are absolute values that are not relocated",
            Some(line),
        );
    }
    let flat = matches!(
        args.format,
        OutputFormatArg::Binary | OutputFormatArg::Srecord | OutputFormatArg::IntelHex
    );
    if flat && let Some((name, addr)) = reserved_over_code(&asm) {
        asm.errors.warning(
            format!(
                "the space section {name} reserves shares addresses with code from ${addr:X} \
                 on in a flat image; give the section its own ORG"
            ),
            None,
        );
    }
    for mut diag in asm.diagnostics() {
        // An INCLUDE names a file from the including file's directory; an
        // editor looks for it from the current one.
        if let Some(path) = asm.include_paths_resolved.get(&diag.filename) {
            let here = std::env::current_dir().unwrap_or_default();
            let path = path.strip_prefix(&here).unwrap_or(path);
            diag.filename = path.to_string_lossy().into_owned();
        }
        eprintln!("{diag}");
    }
    let errors = asm.errors.errors.len() + usize::from(result.is_err() && !asm.errors.has_errors());
    let warnings = asm.errors.warnings.len();
    if errors > 0 {
        return Err(format!(
            "{input_name}: {errors} error(s), {warnings} warning(s), no output written"
        ));
    }
    if args.werror && warnings > 0 {
        return Err(format!(
            "{input_name}: {warnings} warning(s) treated as errors (--Werror), no output written"
        ));
    }

    if flat && let Some(addr) = first_overlap(&asm.code) {
        return Err(format!(
            "code overlaps at ${addr:X}: sections or ORG blocks share addresses in a flat \
             image; give each section its own ORG or use a relocatable format"
        ));
    }
    if !flat {
        check_sections(&asm, args.format == OutputFormatArg::Ieee695)?;
    }
    // Written ahead of the output, which has several exit paths below.
    if let Some(dep_path) = &args.depfile {
        let source = (!reading_stdin).then_some(args.input.as_path());
        fs::write(
            dep_path,
            depfile_contents(&output_path, source, &asm.dependencies),
        )
        .map_err(|e| format!("cannot write depfile '{}': {}", dep_path.display(), e))?;
    }

    // Generate output
    // The relocatable formats assemble the source again with sections
    // moved to find which longwords are addresses.
    let reassemble = |origin: u32, overrides: &[(SectionKind, u32)]| {
        let mut moved = new_assembler(origin);
        moved.set_quiet(true);
        for (kind, at) in overrides {
            moved.sections.set_origin_override(kind.clone(), *at);
        }
        moved.assemble(&source)?;
        Ok(moved)
    };
    let locate = |e: m68k_core::errors::AsmError| {
        let mut asm_err = m68k_core::errors::Diagnostic::from(e);
        asm_err.filename = String::new();
        asm.locate_diagnostic(asm_err).to_string()
    };

    let output_data = match args.format {
        OutputFormatArg::Binary => {
            // Previously concatenated `instr.words` directly, ignoring
            // `instr.pc` entirely — a gap between ORG-separated blocks
            // (e.g. `ORG $1000 / NOP / ORG $1010 / RTS`) collapsed to
            // nothing, producing a file inconsistent with S-Record/Intel-
            // Hex/ELF (which all honor `pc`) and silently dropping DS
            // reservations. generate_binary fills gaps with zero bytes
            // between the lowest and highest instruction address instead.
            // The image covers every byte from the first one emitted or
            // reserved to the last, so check its size before allocating it.
            let start = asm.image_start();
            if let Some((base, end)) = binary_span(&asm.code, Some(asm.end_pc()), start)
                && end - base as u64 > MAX_IMAGE_SIZE
            {
                return Err(format!(
                    "binary output would be {} bytes (limit {} bytes) \
                     — check for a large gap between ORG-separated blocks",
                    end - base as u64,
                    MAX_IMAGE_SIZE
                ));
            }
            match generate_binary_from(&asm.code, Some(asm.end_pc()), start) {
                Some((mut bytes, _base_addr)) => {
                    finish_rom_image(&mut bytes, &args, asm.wordsum_offset())?;
                    asm.write_wordsum(&mut bytes).map_err(|e| e.message)?;
                    bytes
                }
                None => return Err("no code generated".to_string()),
            }
        }
        OutputFormatArg::Srecord => {
            let srec = generate_srecord(&asm.code, &args.srec_name);
            write_output(&output_path, srec.as_bytes())?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                srec.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
        OutputFormatArg::IntelHex => {
            let ihex = generate_intel_hex(&asm.code);
            write_output(&output_path, ihex.as_bytes())?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                ihex.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
        OutputFormatArg::Elf => {
            let elf = generate_elf_sections(&asm.sections, &asm.symbols);
            write_output(&output_path, &elf)?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                elf.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
        OutputFormatArg::Ieee695 => {
            let ieee = generate_ieee695_sections(&asm.sections, &asm.symbols);
            write_output(&output_path, &ieee)?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                ieee.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
        OutputFormatArg::HunkExe => {
            // Debuggers open these paths, so they are absolute; diagnostics
            // keep the short names.
            // `absolute`, not `canonicalize`: no `\\?\` prefix on Windows,
            // and symlinks stay as the editor sees them.
            let main_file = std::path::absolute(&args.input).unwrap_or_else(|_| args.input.clone());
            let line_of = |line_no: usize| {
                let origin = asm.source_origin(line_no)?;
                let path = match &origin.file {
                    Some(name) => asm.include_paths_resolved.get(name)?,
                    None => &main_file,
                };
                Some((path.to_string_lossy().into_owned(), origin.line as u32))
            };
            let line_of: Option<LineOf> = args.linedebug.then_some(&line_of as LineOf);
            let hunk = generate_relocatable_hunk_exe(&asm, line_of, reassemble).map_err(locate)?;
            write_output(&output_path, &hunk)?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                hunk.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
        OutputFormatArg::Prg => {
            let prg = generate_prg(&asm, reassemble).map_err(locate)?;
            write_output(&output_path, &prg)?;
            eprintln!(
                "Assembled {} instructions, {} bytes -> {}",
                asm.code.len(),
                prg.len(),
                output_display(&output_path)
            );
            return write_auxiliary_outputs(&asm, &args, &input_name);
        }
    };

    // Write binary output
    write_output(&output_path, &output_data)?;

    // Summary
    eprintln!(
        "Assembled {} instructions, {} bytes -> {}",
        asm.code.len(),
        output_data.len(),
        output_display(&output_path)
    );

    write_auxiliary_outputs(&asm, &args, &input_name)
}

fn write_auxiliary_outputs(asm: &Assembler, args: &Args, input_name: &str) -> Result<(), String> {
    // Generate listing
    if let Some(listing_path) = &args.listing {
        let mut listing = String::new();
        listing.push_str(&format!("; Listing for {}\n\n", input_name));
        listing.push_str(&format!(
            "{:<8} {:<20} {:<7} {}\n",
            "Address", "Bytes", "Cycles", "Source"
        ));
        listing.push_str(&format!("{:-<8} {:-<20} {:-<7} {:-<}\n", "", "", "", ""));
        // Clocks per instruction on the CPU in force on its line, summed at
        // the end. Instructions the manual of that model has no time for
        // stay blank and are counted.
        let mut models: Vec<&str> = Vec::new();
        let (mut cyc_min, mut cyc_max, mut cyc_unknown) = (0u32, Some(0u32), 0u32);
        // Instructions whose fastest time the manual leaves open.
        let mut cyc_bounds = 0u32;
        for instr in &asm.code {
            let bytes_str: Vec<String> = instr
                .words
                .iter()
                .flat_map(|w| w.to_be_bytes())
                // Words are padded to even length; only the bytes the line
                // really emits (`dc.b 1` is one) belong in the listing.
                .take(instr.size_bytes())
                .map(|b| format!("{b:02X}"))
                .collect();
            // Only the trailing whitespace goes: an instruction without operands
            // moved to column 0 would read as a label and lose its cycles.
            let source = instr.source.as_deref().unwrap_or("").trim_end();
            let (_, mnemonic, ..) = split_line(source);
            let cpu = instr.cpu.unwrap_or(MinCpu::Mc68000);
            let is_instruction = is_timed_instruction(&mnemonic);
            if is_instruction && !models.contains(&cpu.name()) {
                models.push(cpu.name());
            }
            let timing = is_instruction
                .then(|| encoded_timing(instr, cpu, source))
                .flatten();
            let cycles = match &timing {
                Some(t) => {
                    cyc_bounds += u32::from(t.is_upper_bound());
                    cyc_min += t.min;
                    cyc_max = cyc_max.zip(t.max).map(|(a, b)| a + b);
                    t.label.clone()
                }
                None => {
                    if is_instruction {
                        cyc_unknown += 1;
                    }
                    String::new()
                }
            };
            listing.push_str(&format!(
                "${:06X}  {:<20} {:<7} {}\n",
                instr.pc,
                bytes_str.join(" "),
                cycles,
                source
            ));
        }
        if models.is_empty() {
            models.push(&asm.cpu);
        }
        let model = models.join("/");
        let max = cyc_max.map_or("no bound".to_string(), |m| m.to_string());
        listing.push_str(&format!(
            "\n; {model} cycles: {cyc_min} min, {max} max, {cyc_unknown} instructions without timing\n"
        ));
        if cyc_bounds > 0 {
            listing.push_str(&format!(
                "; min includes {cyc_bounds} instructions at their maximum, the only time known\n"
            ));
        }
        fs::write(listing_path, &listing)
            .map_err(|e| format!("cannot write listing '{}': {}", listing_path.display(), e))?;
        eprintln!("Listing written -> {}", listing_path.display());
    }

    // Export symbol table
    if let Some(sym_path) = &args.sym {
        let mut sym_out = String::new();
        sym_out.push_str(&format!("; Symbol table for {}\n\n", input_name));
        let mut syms: Vec<_> = asm.symbols.iter().collect();
        // Case-insensitive order, ties broken by the exact name: `err_exist`
        // and `ERR_EXIST` otherwise came out in hash-map order, so the file
        // differed from run to run.
        syms.sort_by_cached_key(|(name, _)| (name.to_lowercase(), name.to_string()));
        for (name, entry) in &syms {
            sym_out.push_str(&format!("{:<20} = ${:06X}\n", name, entry.value));
        }
        fs::write(sym_path, &sym_out)
            .map_err(|e| format!("cannot write symbol table '{}': {}", sym_path.display(), e))?;
        eprintln!("Symbol table written -> {}", sym_path.display());
    }

    // Generate memory map
    if let Some(map_path) = &args.map {
        let mut map_out = String::new();
        map_out.push_str(&format!("; Memory map for {}\n\n", input_name));
        let mut total_bytes = 0u32;
        for instr in &asm.code {
            let size = instr.size_bytes() as u32;
            map_out.push_str(&format!(
                "${:06X}-${:06X}  {:>6} bytes  {}\n",
                instr.pc,
                instr.pc + size.saturating_sub(1),
                size,
                instr.source.as_deref().unwrap_or("").trim()
            ));
            total_bytes += size;
        }
        map_out.push_str(&format!("\nTotal: {} bytes\n", total_bytes));
        fs::write(map_path, &map_out)
            .map_err(|e| format!("cannot write memory map '{}': {}", map_path.display(), e))?;
        eprintln!("Memory map written -> {}", map_path.display());
    }

    Ok(())
}

/// True when both paths name the same existing file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn main() {
    let args = Args::parse();

    if let Err(e) = run(args) {
        eprintln!("error: {}", e);
        process::exit(1);
    }
}
