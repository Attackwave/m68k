//! `WORDSUM` / `.wordsum`: the checksum field of an output file.

use std::path::PathBuf;
use std::process::Command;

/// A directory of its own for each test, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("m68k-wordsum-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        std::fs::write(self.0.join(name), content).unwrap();
    }

    /// Runs the assembler in the directory, output to `out`.
    fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let out = self.0.join("out");
        let _ = std::fs::remove_file(&out);
        let result = Command::new(env!("CARGO_BIN_EXE_m68k-asm"))
            .current_dir(&self.0)
            .args(["-o", "out"])
            .args(args)
            .output()
            .expect("run m68k-asm");
        if result.status.success() {
            Ok(std::fs::read(&out).unwrap())
        } else {
            assert!(!out.exists(), "a failed run must write nothing");
            Err(String::from_utf8_lossy(&result.stderr).into_owned())
        }
    }

    fn motorola(&self, source: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        self.write("a.s", source);
        self.run(&[args, &["a.s"]].concat())
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn long(file: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(file[at..at + 4].try_into().unwrap())
}

/// The definition, byte by byte rather than word by word: a byte at an even
/// offset is the high half of its word.
fn expected(file: &[u8], field: usize) -> u32 {
    let mut sum = 0u64;
    for (i, &b) in file.iter().enumerate() {
        if !(field..field + 4).contains(&i) {
            sum += u64::from(b) << if i % 2 == 0 { 8 } else { 0 };
        }
    }
    sum as u32
}

fn check(file: &[u8], field: usize) {
    assert_ne!(long(file, field), 0);
    assert_eq!(long(file, field), expected(file, field), "{file:02X?}");
}

const HEADER: &str = "HEAD MACRO\n dc.l \\1\n WORDSUM\n ENDM\n";

#[test]
fn field_in_a_header_before_code_and_data() {
    let d = Dir::new("header");
    d.write("blob", [0xFF, 0xFE, 0xFD]);
    let body = "start: move.l #start,d0\n rts\nend_text:\n SECTION d,DATA\n org end_text\n incbin 'blob'\n";
    // INCBIN fills its odd length up to a word.
    let even = d
        .motorola(&format!("{HEADER} HEAD $12345678\n{body}"), &[])
        .unwrap();
    assert_eq!(even.len(), 8 + 8 + 4);
    check(&even, 4);

    // Odd length, and an origin other than 0: offsets count from the
    // start of the file.
    let odd = d
        .motorola(
            &format!(" org $1000\n{HEADER} HEAD $12345678\n{body} dc.b 1\n"),
            &[],
        )
        .unwrap();
    assert_eq!(odd.len(), 21);
    check(&odd, 4);

    // Nothing but trailing reserved space follows a field at offset 0.
    let first = d.motorola(" wordsum\n dc.w 7\n ds.b 5\n", &[]).unwrap();
    assert_eq!(first, [0, 0, 0, 7, 0, 7, 0, 0, 0, 0, 0]);
}

#[test]
fn a_label_names_the_field_and_the_word_stays_a_symbol() {
    let d = Dir::new("label");
    for label in ["sum: WORDSUM", "sum WORDSUM", "sum:\n WordSum"] {
        let file = d
            .motorola(&format!(" dc.w 1\n{label}\n dc.l sum\n"), &[])
            .unwrap();
        assert_eq!(file, [0, 1, 0, 0, 0, 3, 0, 0, 0, 2], "{label}");
    }
    // A routine of that name, called directly and through a macro.
    let file = d
        .motorola(
            "CALL MACRO\n bsr.w \\1\n ENDM\n CALL wordsum\n bsr.w wordsum\nwordsum:\n rts\n",
            &[],
        )
        .unwrap();
    assert_eq!(file, [0x61, 0, 0, 6, 0x61, 0, 0, 2, 0x4E, 0x75]);
}

#[test]
fn padding_is_summed() {
    let d = Dir::new("pad");
    let source = " dc.w 1\n wordsum\n dc.b 2\n";
    let plain = d.motorola(source, &[]).unwrap();
    check(&plain, 2);
    let padded = d.motorola(source, &["--pad", "15"]).unwrap();
    assert_eq!(padded.len(), 15);
    check(&padded, 2);
    assert_eq!(long(&padded, 2), 1 + 0x2FF + 3 * 0xFFFF + 0xFF00);

    d.write("g.s", "\t.text\n\t.word 1\n\t.wordsum\n\t.byte 2\n");
    let gas = d
        .run(&["--syntax", "gas", "--pad", "15", "--fill", "$FF", "g.s"])
        .unwrap();
    assert_eq!(gas.len(), 15);
    check(&gas, 2);
}

#[test]
fn listing_shows_the_final_value_and_map_and_sym_do_not_change() {
    let d = Dir::new("listing");
    let args = [
        "--pad", "16", "-l", "o.lst", "--map", "o.map", "--sym", "o.sym",
    ];
    let read = |name: &str| std::fs::read_to_string(d.0.join(name)).unwrap();
    let file = d.motorola("a: dc.w 1\ns: wordsum\n nop\n", &args).unwrap();
    let hex: Vec<String> = file[2..6].iter().map(|b| format!("{b:02X}")).collect();
    let listing = read("o.lst");
    let line = listing.lines().find(|l| l.contains("wordsum")).unwrap();
    assert!(line.starts_with(&format!("$000002  {}", hex.join(" "))));
    assert!(
        listing.contains("4 min, 4 max, 0 instructions without timing"),
        "{listing}"
    );
    let (map, sym) = (read("o.map"), read("o.sym"));
    d.motorola("a: dc.w 1\ns: dc.l 0\n nop\n", &args).unwrap();
    assert_eq!(map.replace("wordsum", "dc.l 0"), read("o.map"));
    assert_eq!(sym, read("o.sym"));
}

#[test]
fn written_after_the_cartridge_checksum() {
    let d = Dir::new("megadrive");
    let args = ["--checksum", "megadrive"];
    let source = |at: u32| {
        format!(
            " ds.b {at}\n wordsum\n ds.b {}\n dc.w $1234,$F000\n",
            0x200 - 4 - at
        )
    };
    // Next to the cartridge's word on either side.
    for at in [0x18A, 0x190] {
        let file = d.motorola(&source(at), &args).unwrap();
        assert_eq!(file[0x18E..0x190], [0x02, 0x34]);
        check(&file, at as usize);
        assert_eq!(long(&file, at as usize), 0x234 + 0x1234 + 0xF000);
    }
    for at in [0x18C, 0x18E] {
        let e = d.motorola(&source(at), &args).unwrap_err();
        assert!(e.contains("inside the WORDSUM field"), "{e}");
    }
    // Inside the cartridge's own range the field counts as 0 there, too.
    let file = d
        .motorola(" ds.b $200\n dc.w 5\n wordsum\n", &args)
        .unwrap();
    assert_eq!(file[0x18E..0x190], [0, 5]);
    assert_eq!(long(&file, 0x202), 10);
}

#[test]
fn gas_sums_the_relocation_table() {
    let d = Dir::new("gas");
    let build = |target: &str| {
        d.write(
            "crt0.s",
            "\t.text\n\t.long 0x12345678\n\t.wordsum\n_start:\trts\n",
        );
        d.write(
            "m.s",
            format!(
                "\t.data\n\t.zero 6\np:\t.long {target}\nq:\t.byte 1,2,3,4\n\t.byte 0\n\t.reloc_table\n"
            ),
        );
        d.run(&["--syntax", "gas", "crt0.s", "m.s"]).unwrap()
    };
    let (p, q, none) = (build("p"), build("q"), build("0"));
    for file in [&p, &q, &none] {
        check(file, 4);
    }
    assert_eq!(long(&q, 4), long(&p, 4) + 4);
    // Without the fixup the table is a zero longword: both the pointer
    // and the table's bytes leave the sum.
    assert_eq!(p.len(), none.len() + 1);
    assert_ne!(long(&p, 4), long(&none, 4));
    // The table's own bytes are in it.
    let table = p.len() - 5;
    assert_eq!(long(&p, table), 0x12);
    let without = expected(&p[..table], 4);
    assert_ne!(long(&p, 4), without);
}

#[test]
fn errors() {
    let d = Dir::new("errors");
    let fails = |source: &str, args: &[&str], want: &[&str]| {
        let e = d.motorola(source, args).expect_err(source);
        for w in want {
            assert!(e.contains(w), "{source}: {w:?} not in {e}");
        }
    };
    fails(
        " wordsum\n nop\n wordsum\n",
        &[],
        &["a.s:3", "only one WORDSUM", "a.s:1"],
    );
    d.write("h.i", "\n wordsum\n");
    fails(
        " include 'h.i'\n wordsum\n",
        &[],
        &["a.s:2", "the first is at h.i:2"],
    );
    fails(" dc.b 1\n wordsum\n", &[], &["a.s:2", "odd offset $1"]);
    // The file's offset counts, not the address.
    fails(
        " org $1001\n dc.b 1\n wordsum\n",
        &[],
        &["a.s:3", "odd offset $1"],
    );
    assert!(d.motorola(" org $1001\n wordsum\n dc.b 1\n", &[]).is_ok());
    fails(" wordsum.l\n", &[], &["a.s:1", "no operands"]);
    fails(" wordsum 1\n", &[], &["a.s:1", "no operands"]);
    for format in ["srecord", "intel-hex", "elf", "ieee695", "hunk-exe", "prg"] {
        fails(
            " nop\n wordsum\n",
            &["-f", format],
            &["a.s:2", "binary output only"],
        );
    }

    let gas = |files: &[&str], want: &[&str]| {
        let e = d
            .run(&[&["--syntax", "gas"], files].concat())
            .expect_err("must fail");
        for w in want {
            assert!(e.contains(w), "{w:?} not in {e}");
        }
    };
    d.write("1.s", "\t.text\n\t.wordsum\n");
    d.write("2.s", "\t.data\n\n\t.wordsum\n");
    gas(&["1.s", "2.s"], &["2.s:3", "only one .wordsum", "1.s:2"]);
    d.write("3.s", "\t.data\n\t.byte 1\n\t.wordsum\n");
    gas(&["3.s"], &["3.s:3", "odd offset $1"]);
    d.write("4.s", "\t.bss\n\t.wordsum\n");
    gas(&["4.s"], &["4.s:2", "stored in the image"]);
    d.write("5.s", "\t.data\n\t.wordsum 1\n");
    gas(&["5.s"], &["5.s:2", "takes no arguments"]);
    gas(&["1.s", "-f", "elf"], &["not supported with --syntax gas"]);
}
