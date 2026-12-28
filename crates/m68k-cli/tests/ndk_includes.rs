//! Every assembler header of an Amiga NDK must assemble on its own.
//!
//! Ignored by default because the NDK is not redistributable. File names
//! have to be in the case the headers use (lower):
//! `M68K_NDK=<NDK>/Include_I cargo test -p m68k-cli --test ndk_includes -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::process::Command;

/// Headers that are themselves incomplete, in at least one of NDK 3.1, 3.5
/// and 3.2, with the text of the error each has to give.
const BROKEN: &[(&str, &str)] = &[
    // A name of 13 characters as a number.
    ("datatypes/textclass.i", "character constant"),
    // Two structures with the same field names.
    ("datatypes/pictureclass.i", "already defined"),
    ("datatypes/animationclass.i", "already defined"),
    ("datatypes/datatypesclass.i", "already defined"),
    ("datatypes/soundclass.i", "already defined"),
    ("datatypes/textclass.i", "already defined"),
    ("devices/printer.i", "already defined"),
    ("workbench/icon.i", "already defined"),
    // Uses names of headers it does not include.
    ("devices/newstyle.i", "undefined symbol: IO_ACTUAL"),
    ("prefs/workbench.i", "undefined symbol: ra_SIZEOF"),
    // The includer defines FUNCDEF.
    ("exec/exec_lib.i", "FUNCDEF"),
    // A structure macro without its second argument.
    ("prefs/printertxt.i", "SET requires a value"),
    ("resources/tuples.i", "unexpected end of expression"),
];

fn headers(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            headers(&path, found);
        } else if path.extension().is_some_and(|e| e == "i") {
            found.push(path);
        }
    }
}

#[test]
#[ignore]
fn every_ndk_header_assembles() {
    let Some(root) = std::env::var_os("M68K_NDK").map(PathBuf::from) else {
        eprintln!("M68K_NDK not set, skipping");
        return;
    };
    let mut files = Vec::new();
    headers(&root, &mut files);
    assert!(!files.is_empty(), "no .i file in {}", root.display());

    let dir = std::env::temp_dir().join(format!("m68k-ndk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("header.s");
    let mut failed = Vec::new();
    for file in &files {
        let name = file.strip_prefix(&root).unwrap().to_string_lossy();
        std::fs::write(&source, format!("\tinclude\t\"{name}\"\n\tdc.l\t0\n")).unwrap();
        let run = Command::new(env!("CARGO_BIN_EXE_m68k-asm"))
            .args(["-f", "binary", "-I"])
            .arg(&root)
            .arg("-o")
            .arg(dir.join("header.bin"))
            .arg(&source)
            .output()
            .expect("run m68k-asm");
        let stderr = String::from_utf8_lossy(&run.stderr);
        let known = BROKEN
            .iter()
            .any(|(header, error)| *header == name && stderr.contains(error));
        if !run.status.success() && !known {
            failed.push(format!("{name}: {}", stderr.lines().next().unwrap_or("")));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    println!("{} headers", files.len());
}
