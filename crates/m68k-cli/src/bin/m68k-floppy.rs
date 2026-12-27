//! CLI entry point for floppy image inspection.

use std::io::Write;
use std::path::PathBuf;
use std::process;

use clap::{Parser, ValueEnum};
use m68k_floppy::amigados::{AmigaFs, DirEntry};
use m68k_floppy::factory::{Backend, open_floppy_image};
use m68k_floppy::fat12::Fat12;
use m68k_floppy::floppy_base::FloppyImageReader;

/// Directory nesting depth for `--list-all`/`--extract-all`. Deep enough
/// for any real Workbench layout, bounded so a corrupt image with a cyclic
/// directory chain can't loop forever.
const MAX_WALK_DEPTH: usize = 64;

#[derive(Copy, Clone, Debug, ValueEnum)]
enum BackendArg {
    Auto,
    Adf,
    Native,
    Uae,
    St,
    Msa,
}

impl From<BackendArg> for Backend {
    fn from(b: BackendArg) -> Self {
        match b {
            BackendArg::Auto => Backend::Auto,
            BackendArg::Adf => Backend::Adf,
            BackendArg::Native => Backend::Native,
            BackendArg::Uae => Backend::Uae,
            BackendArg::St => Backend::St,
            BackendArg::Msa => Backend::Msa,
        }
    }
}

/// The filesystem on an image, decided by its boot sector: AmigaDOS
/// announces itself with `DOS`, anything else is tried as FAT12.
enum Mounted<'a> {
    Amiga(AmigaFs<'a>),
    Fat(Fat12<'a>),
}

impl<'a> Mounted<'a> {
    fn mount(reader: &'a mut dyn FloppyImageReader, tracks: u32) -> Result<Self, String> {
        let boot = reader
            .read_sector(0, 0, 0)
            .map_err(|e| format!("cannot read boot sector: {}", e))?;
        if boot.starts_with(b"DOS") {
            AmigaFs::mount(reader, tracks).map(Mounted::Amiga)
        } else {
            Fat12::mount(reader).map(Mounted::Fat)
        }
        .map_err(|e| format!("cannot mount filesystem: {}", e))
    }

    fn list_dir_at_path(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        match self {
            Mounted::Amiga(fs) => fs.list_dir_at_path(path),
            Mounted::Fat(fs) => fs.list_dir_at_path(path),
        }
        .map_err(|e| format!("cannot list directory: {}", e))
    }

    fn walk(&mut self, path: &str) -> Result<Vec<(String, DirEntry)>, String> {
        match self {
            Mounted::Amiga(fs) => fs.walk(path, MAX_WALK_DEPTH),
            Mounted::Fat(fs) => fs.walk(path, MAX_WALK_DEPTH),
        }
        .map_err(|e| format!("cannot walk filesystem: {}", e))
    }

    fn read_file_at_path(&mut self, path: &str) -> Result<Vec<u8>, String> {
        match self {
            Mounted::Amiga(fs) => fs.read_file_at_path(path),
            Mounted::Fat(fs) => fs.read_file_at_path(path),
        }
        .map_err(|e| format!("cannot extract '{}': {}", path, e))
    }

    fn read_file(&mut self, entry: &DirEntry) -> Result<Vec<u8>, String> {
        match self {
            Mounted::Amiga(fs) => fs.read_file(entry.block),
            Mounted::Fat(fs) => fs.read_file(entry),
        }
        .map_err(|e| e.to_string())
    }
}

#[derive(Parser, Debug)]
#[command(name = "m68k-floppy", version)]
#[command(about = "Inspect and write Amiga and Atari ST floppy disk images", long_about = None)]
struct Args {
    /// Path to the disk image (.adf, .ipf, .st or .msa)
    image: PathBuf,

    /// Backend to use (default: auto-detect from extension)
    #[arg(long, value_enum, default_value = "auto")]
    backend: BackendArg,

    /// Dump the bootblock (1024 bytes) to stdout
    #[arg(long)]
    bootblock: bool,

    /// Dump a specific sector to stdout: TRACK SIDE SECTOR
    #[arg(long, num_args = 3, value_names = ["TRACK", "SIDE", "SECTOR"])]
    sector: Option<Vec<u32>>,

    /// List an AmigaDOS (OFS/FFS) directory. Takes an optional path, e.g.
    /// `--list` for the root or `--list C` for a subdirectory
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    list: Option<String>,

    /// Recursively list the whole filesystem (optionally from a
    /// subdirectory), showing each entry's full path
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    list_all: Option<String>,

    /// Extract a file from the AmigaDOS filesystem and write it to stdout,
    /// or to --output if given. Accepts a path, e.g. `Libs/diskfont.library`
    #[arg(long, value_name = "PATH")]
    extract: Option<String>,

    /// Extract every file into the given directory, recreating the disk's
    /// directory structure
    #[arg(long, value_name = "DIR")]
    extract_all: Option<PathBuf>,

    /// Output file for --extract (default: stdout)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Total disk tracks, for AmigaDOS filesystem operations
    /// (--list/--extract/--fix-bootblock); 80 is standard for DD/HD ADFs
    #[arg(long, default_value = "80")]
    tracks: u32,

    /// Recompute and repair the bootblock checksum in place
    #[arg(long)]
    fix_bootblock: bool,

    /// Create a new empty, mountable disk image at IMAGE with the given
    /// volume name, then apply any write options below to it: AmigaDOS
    /// (OFS, or FFS with --ffs), or a 720 KiB FAT12 disk when IMAGE ends
    /// in .st
    #[arg(long, value_name = "VOLUME_NAME")]
    format: Option<String>,

    /// Use FFS instead of OFS when creating an AmigaDOS disk with --format
    #[arg(long)]
    ffs: bool,

    // Every write option can be given more than once. The pair options
    // used to be collected into one flat list of which only the first two
    // values were read, so a second --add-file was silently dropped.
    /// Write a local file into the image: --add-file LOCAL DISK_PATH
    /// (repeatable). On FAT12 the name must fit 8.3
    #[arg(long, num_args = 2, value_names = ["LOCAL", "DISK_PATH"])]
    add_file: Vec<String>,

    /// Delete a file from the image (repeatable)
    #[arg(long, value_name = "PATH")]
    delete_file: Vec<String>,

    /// Create a directory in the image (repeatable; created before files
    /// are added)
    #[arg(long, value_name = "PATH")]
    make_dir: Vec<String>,

    /// Delete an empty directory from the image (repeatable)
    #[arg(long, value_name = "PATH")]
    delete_dir: Vec<String>,

    /// Rename or move an entry: --rename FROM TO (repeatable)
    #[arg(long, num_args = 2, value_names = ["FROM", "TO"])]
    rename: Vec<String>,

    /// Set an entry's comment: --set-comment PATH TEXT (repeatable;
    /// AmigaDOS only)
    #[arg(long, num_args = 2, value_names = ["PATH", "TEXT"])]
    set_comment: Vec<String>,

    /// Set an entry's protection bits: --set-protection PATH BITS
    /// (decimal, or hex with a 0x prefix; repeatable; AmigaDOS only)
    #[arg(long, num_args = 2, value_names = ["PATH", "BITS"])]
    set_protection: Vec<String>,
}

/// Whether any option that modifies the filesystem was given.
fn has_write_ops(args: &Args) -> bool {
    args.format.is_some()
        || !args.add_file.is_empty()
        || !args.delete_file.is_empty()
        || !args.make_dir.is_empty()
        || !args.delete_dir.is_empty()
        || !args.rename.is_empty()
        || !args.set_comment.is_empty()
        || !args.set_protection.is_empty()
}

/// Whether the image path has the extension `ext`, compared without
/// regard to case.
fn has_extension(args: &Args, ext: &str) -> bool {
    args.image
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Apply every requested filesystem modification, in a fixed order, to a
/// raw image buffer and write it back.
///
/// These operate on the raw image bytes rather than through the backend
/// abstraction: IPF is a flux-level format that cannot be written back,
/// UAE-extended images have variable-length tracks, and MSA is an
/// archive. A plain sector-addressable image (ADF, ST) is the only kind a
/// filesystem writer applies to, so that is what this requires. The
/// filesystem is the one the boot sector announces, as for reading; a
/// new image is AmigaDOS unless its name ends in `.st`.
fn run_write_ops(args: &Args) -> Result<(), String> {
    use m68k_floppy::adf_writer;
    use m68k_floppy::fat12_write;

    if has_extension(args, "msa") {
        return Err("an MSA archive cannot be written; use a .st image".into());
    }
    let (mut image, fat) = match &args.format {
        Some(volume_name) if has_extension(args, "st") => {
            if args.ffs {
                return Err("--ffs applies to AmigaDOS images, not to a .st image".into());
            }
            let created = fat12_write::format_empty_st_disk(volume_name, 2)
                .map_err(|e| format!("cannot format image: {}", e))?;
            eprintln!(
                "Formatted FAT12 volume {:?} ({} KiB)",
                volume_name,
                created.len() / 1024
            );
            (created, true)
        }
        Some(volume_name) => {
            let created = if args.ffs {
                adf_writer::format_empty_ffs_disk(volume_name)
            } else {
                adf_writer::format_empty_ofs_disk(volume_name)
            }
            .map_err(|e| format!("cannot format image: {}", e))?;
            eprintln!(
                "Formatted {} volume {:?} ({} KiB)",
                if args.ffs { "FFS" } else { "OFS" },
                volume_name,
                created.len() / 1024
            );
            (created, false)
        }
        None => {
            let image =
                std::fs::read(&args.image).map_err(|e| format!("cannot read image: {}", e))?;
            let fat = !image.starts_with(b"DOS");
            (image, fat)
        }
    };

    if fat {
        fat_write_ops(args, &mut image)?;
        std::fs::write(&args.image, &image).map_err(|e| format!("cannot write image: {}", e))?;
    } else {
        amiga_write_ops(args, &mut image)?;
        adf_writer::write_adf_file(&args.image, &image)
            .map_err(|e| format!("cannot write image: {}", e))?;
    }
    eprintln!("Image written to {}", args.image.display());
    Ok(())
}

/// The write options on a FAT12 image, in the same order as for AmigaDOS.
/// FAT has no comments or protection bits, so those options are refused.
fn fat_write_ops(args: &Args, image: &mut Vec<u8>) -> Result<(), String> {
    use m68k_floppy::fat12_write::Fat12Writer;

    if !args.set_comment.is_empty() || !args.set_protection.is_empty() {
        return Err("FAT12 has no comments or protection bits".into());
    }
    let mut fs = Fat12Writer::mount(image)
        .map_err(|e| format!("cannot mount filesystem for writing: {}", e))?;
    for path in &args.make_dir {
        fs.create_dir(path)
            .map_err(|e| format!("cannot create directory {:?}: {}", path, e))?;
        eprintln!("Created directory {}", path);
    }
    for [local, target] in args.add_file.as_chunks::<2>().0 {
        let data = std::fs::read(local).map_err(|e| format!("cannot read {:?}: {}", local, e))?;
        fs.write_file(target, &data)
            .map_err(|e| format!("cannot write {:?}: {}", target, e))?;
        eprintln!("Wrote {} ({} bytes) to {}", local, data.len(), target);
    }
    for pair in args.rename.as_chunks::<2>().0 {
        fs.rename(&pair[0], &pair[1])
            .map_err(|e| format!("cannot rename {:?}: {}", pair[0], e))?;
        eprintln!("Renamed {} to {}", pair[0], pair[1]);
    }
    for path in &args.delete_file {
        fs.delete_file(path)
            .map_err(|e| format!("cannot delete {:?}: {}", path, e))?;
        eprintln!("Deleted {}", path);
    }
    for path in &args.delete_dir {
        fs.delete_dir(path)
            .map_err(|e| format!("cannot delete directory {:?}: {}", path, e))?;
        eprintln!("Deleted directory {}", path);
    }
    eprintln!("{} clusters free", fs.free_clusters());
    Ok(())
}

/// The write options on an AmigaDOS image.
fn amiga_write_ops(args: &Args, image: &mut Vec<u8>) -> Result<(), String> {
    use m68k_floppy::amigados_write::AmigaFsWriter;

    {
        let mut fs = AmigaFsWriter::mount(image)
            .map_err(|e| format!("cannot mount filesystem for writing: {}", e))?;

        // Kinds run in a fixed order (directories first, deletions last);
        // within a kind, in the order given.
        for path in &args.make_dir {
            fs.create_dir(path)
                .map_err(|e| format!("cannot create directory {:?}: {}", path, e))?;
            eprintln!("Created directory {}", path);
        }

        for [local, amiga] in args.add_file.as_chunks::<2>().0 {
            let data =
                std::fs::read(local).map_err(|e| format!("cannot read {:?}: {}", local, e))?;
            fs.write_file(amiga, &data)
                .map_err(|e| format!("cannot write {:?}: {}", amiga, e))?;
            eprintln!("Wrote {} ({} bytes) to {}", local, data.len(), amiga);
        }

        for pair in args.rename.as_chunks::<2>().0 {
            fs.rename(&pair[0], &pair[1])
                .map_err(|e| format!("cannot rename {:?}: {}", pair[0], e))?;
            eprintln!("Renamed {} to {}", pair[0], pair[1]);
        }

        for pair in args.set_comment.as_chunks::<2>().0 {
            fs.set_comment(&pair[0], &pair[1])
                .map_err(|e| format!("cannot set comment on {:?}: {}", pair[0], e))?;
        }

        for pair in args.set_protection.as_chunks::<2>().0 {
            let raw = &pair[1];
            let bits = match raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => raw.parse::<u32>(),
            }
            .map_err(|e| format!("invalid protection bits {:?}: {}", raw, e))?;
            fs.set_protection(&pair[0], bits)
                .map_err(|e| format!("cannot set protection on {:?}: {}", pair[0], e))?;
        }

        for path in &args.delete_file {
            fs.delete_file(path)
                .map_err(|e| format!("cannot delete {:?}: {}", path, e))?;
            eprintln!("Deleted {}", path);
        }

        for path in &args.delete_dir {
            fs.delete_dir(path)
                .map_err(|e| format!("cannot delete directory {:?}: {}", path, e))?;
            eprintln!("Deleted directory {}", path);
        }

        eprintln!("{} blocks free", fs.free_blocks());
    }
    Ok(())
}

fn run(args: Args) -> Result<(), String> {
    if has_write_ops(&args) {
        let other = [
            (args.fix_bootblock, "--fix-bootblock"),
            (args.bootblock, "--bootblock"),
            (args.sector.is_some(), "--sector"),
            (args.list.is_some(), "--list"),
            (args.list_all.is_some(), "--list-all"),
            (args.extract.is_some(), "--extract"),
            (args.extract_all.is_some(), "--extract-all"),
        ];
        if let Some((_, name)) = other.iter().find(|(given, _)| *given) {
            return Err(format!(
                "{name} cannot be combined with options that change the image; run it separately"
            ));
        }
        return run_write_ops(&args);
    }

    if args.fix_bootblock {
        let mut image =
            std::fs::read(&args.image).map_err(|e| format!("cannot read image: {}", e))?;
        m68k_floppy::adf_writer::fix_bootblock_checksum(&mut image)
            .map_err(|e| format!("cannot fix bootblock: {}", e))?;
        std::fs::write(&args.image, &image)
            .map_err(|e| format!("cannot write repaired image: {}", e))?;
        println!("Bootblock checksum repaired.");
        return Ok(());
    }

    let mut reader =
        open_floppy_image(&args.image, args.backend.into()).map_err(|e| e.to_string())?;

    if args.bootblock {
        let data = reader
            .get_bootblock()
            .map_err(|e| format!("Error reading bootblock: {}", e))?;
        std::io::stdout()
            .write_all(&data)
            .map_err(|e| e.to_string())?;
    } else if let Some(sector) = args.sector {
        let (track, side, sec) = (sector[0], sector[1], sector[2]);
        let data = reader
            .read_sector(track, side, sec)
            .map_err(|e| format!("Error reading sector: {}", e))?;
        std::io::stdout()
            .write_all(&data)
            .map_err(|e| e.to_string())?;
    } else if let Some(path) = &args.list {
        let mut fs = Mounted::mount(&mut reader, args.tracks)?;
        let entries = fs.list_dir_at_path(path)?;
        for entry in entries {
            if entry.is_dir {
                println!("{:>10}  {}/", "<DIR>", entry.name);
            } else {
                println!("{:>10}  {}", entry.size, entry.name);
            }
        }
    } else if let Some(path) = &args.list_all {
        let mut fs = Mounted::mount(&mut reader, args.tracks)?;
        let entries = fs.walk(path)?;
        for (full_path, entry) in entries {
            if entry.is_dir {
                println!("{:>10}  {}/", "<DIR>", full_path);
            } else {
                println!("{:>10}  {}", entry.size, full_path);
            }
        }
    } else if let Some(name) = &args.extract {
        let mut fs = Mounted::mount(&mut reader, args.tracks)?;
        let data = fs.read_file_at_path(name)?;
        match &args.output {
            Some(path) => {
                std::fs::write(path, &data).map_err(|e| format!("cannot write output: {}", e))?;
            }
            None => {
                std::io::stdout()
                    .write_all(&data)
                    .map_err(|e| e.to_string())?;
            }
        }
    } else if let Some(dest) = &args.extract_all {
        let mut fs = Mounted::mount(&mut reader, args.tracks)?;
        let entries = fs.walk("")?;
        let mut files = 0usize;
        let mut dirs = 0usize;
        let mut unreadable = 0usize;
        let mut written = std::collections::HashSet::new();
        for (full_path, entry) in entries {
            // Reject path components that would escape the destination
            // directory. AmigaDOS names can legally contain characters
            // that mean something else to the host filesystem.
            if !is_safe_relative_path(&full_path) {
                eprintln!("skipping unsafe path: {}", full_path);
                continue;
            }
            let target = dest.join(&full_path);
            if entry.is_dir {
                std::fs::create_dir_all(&target)
                    .map_err(|e| format!("cannot create '{}': {}", target.display(), e))?;
                dirs += 1;
            } else {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("cannot create '{}': {}", parent.display(), e))?;
                }
                // The other files of a damaged disk are still worth having.
                let data = match fs.read_file(&entry) {
                    Ok(data) => data,
                    Err(e) => {
                        eprintln!("cannot read '{full_path}': {e}");
                        unreadable += 1;
                        continue;
                    }
                };
                // A damaged directory can hold a name twice.
                if !written.insert(target.clone()) {
                    return Err(format!("the image holds '{full_path}' more than once"));
                }
                std::fs::write(&target, &data)
                    .map_err(|e| format!("cannot write '{}': {}", target.display(), e))?;
                files += 1;
            }
        }
        eprintln!("extracted {} files and {} directories", files, dirs);
        if unreadable > 0 {
            return Err(format!("{unreadable} file(s) could not be read"));
        }
    } else {
        eprintln!(
            "No action specified; pass --bootblock, --sector TRACK SIDE SECTOR, --list [PATH], --list-all [PATH], --extract PATH, --extract-all DIR, or --fix-bootblock"
        );
    }

    Ok(())
}

/// True when `path` is a plain relative path whose every component is a
/// normal name, so joining it onto a destination directory cannot escape it.
/// Empty components (a leading `/` or `//`), `.`, `..`, and characters that
/// carry meaning on some host (`\\`, `:`, NUL) are refused.
fn is_safe_relative_path(path: &str) -> bool {
    path.split('/')
        .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains(['\\', ':', '\0']))
}

fn main() {
    let args = Args::parse();
    if let Err(e) = run(args) {
        eprintln!("Error: {}", e);
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::is_safe_relative_path;

    #[test]
    fn extraction_paths_stay_inside_the_destination() {
        assert!(is_safe_relative_path("s/Startup-Sequence"));
        assert!(is_safe_relative_path("a b.txt"));
        for bad in [
            "/tmp/x", "a//b", "a/", "", ".", "..", "a/../b", "c:\\x", "x:y", "a\0b",
        ] {
            assert!(!is_safe_relative_path(bad), "{bad:?}");
        }
    }
}
