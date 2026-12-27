//! What the output formats store and refuse, and which files a run writes.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("m68k-formats-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.0.join(name)).unwrap()
    }

    fn run(&self, args: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_m68k-asm"))
            .current_dir(&self.0)
            .args(args.split_whitespace())
            .output()
            .expect("run m68k-asm")
    }

    fn ok(&self, args: &str) -> String {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args}: {stderr}");
        stderr
    }

    fn error(&self, args: &str) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args} succeeded");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

#[test]
fn org_alone_takes_no_space() {
    let d = Dir::new("org");
    d.write("a.s", "\torg $1000\n\tsection main,code\ns:\tnop\n\trts\n");
    for format in ["elf", "ieee695", "hunk-exe"] {
        d.ok(&format!("a.s -f {format} -o a.out"));
        assert!(d.read("a.out").len() < 1000, "{format}");
    }
}

#[test]
fn sections_with_an_origin_keep_their_order_and_place() {
    let d = Dir::new("order");
    d.write(
        "a.s",
        "\tnop\n\tsection foo,$2000\n\tdc.w 1\n\tsection bar,$3000\n\tdc.w 2\n\
         \tsection foo,$2000\n\tdc.w 3\n",
    );
    d.ok("a.s -f hunk-exe -o 0");
    for _ in 0..8 {
        d.ok("a.s -f hunk-exe -o 1");
        assert_eq!(d.read("0"), d.read("1"));
    }
}

#[test]
fn what_a_format_cannot_hold_is_an_error() {
    let d = Dir::new("refuse");
    d.write("prg.s", "tab:\tdc.l tab,x\nx:\tdc.w 1\n");
    assert!(
        d.error("prg.s -f prg -o o")
            .contains("starts with an address")
    );
    d.write("bss.s", "\tnop\n\tsection bss,bss\n\tdc.w 1\n\tds.b 4\n");
    for format in ["prg", "hunk-exe"] {
        let error = d.error(&format!("bss.s -f {format} -o o"));
        assert!(
            error.contains("bss.s:3") && error.contains("BSS"),
            "{error}"
        );
    }
    d.write("equ.s", "A equ 1\n");
    d.write("big.s", "\torg $f0000000\n\tnop\n\torg 0\n\tnop\n");
    for format in ["elf", "ieee695", "hunk-exe", "prg"] {
        let error = d.error(&format!("equ.s -f {format} -o o"));
        assert!(error.contains("no code generated"), "{error}");
        let error = d.error(&format!("big.s -f {format} -o o"));
        assert!(error.contains("limit"), "{error}");
    }
    d.write("align.s", "\tnop\n\talign 30\n");
    assert!(d.error("align.s -o o").contains("padding"));
    d.write("org.s", "\torg $100000000\n\tnop\n");
    assert!(d.error("org.s -o o").contains("32 bits"));
}

#[test]
fn space_reserved_over_code_is_reported() {
    let d = Dir::new("overlap");
    d.write("a.s", "\tmove.l d0,b\n\tsection bss,bss\nb:\tds.l 1\n");
    assert!(d.ok("a.s -o o").contains("shares addresses"));
    assert!(!d.ok("a.s -f hunk-exe -o o").contains("shares addresses"));
}

#[test]
fn optimizing_keeps_labels_relocatable() {
    let d = Dir::new("optimize");
    d.write(
        "a.s",
        "\tmove.l v,d0\n\tmove.l 4,a6\n\trts\n\tsection data,data\nv:\tdc.l 1\n",
    );
    for format in ["prg", "hunk-exe"] {
        d.ok(&format!("a.s --optimize -f {format} -o o"));
        let short = [0x2C, 0x78, 0x00, 0x04];
        assert!(d.read("o").windows(4).any(|w| w == short), "{format}");
    }
}

#[test]
fn no_output_replaces_a_source_or_another_output() {
    let d = Dir::new("overwrite");
    let source = "\tinclude \"i.i\"\n\tnop\n";
    d.write("a.s", source);
    d.write("i.i", "K equ 1\n");
    for option in ["--sym", "--map", "-l", "--depfile", "--stack-report"] {
        for file in ["a.s", "i.i"] {
            assert!(
                d.error(&format!("a.s -o o {option} {file}"))
                    .contains("source file")
            );
        }
        let error = d.error(&format!("a.s -o same {option} same"));
        assert!(error.contains("two outputs"), "{error}");
    }
    assert!(d.error("a.s -o i.i").contains("source file"));
    assert_eq!(d.read("a.s"), source.as_bytes());
    assert_eq!(d.read("i.i"), b"K equ 1\n");
}

#[test]
fn messages_stay_out_of_the_output_and_come_once() {
    let d = Dir::new("messages");
    d.write("a.s", "\tprintt \"hello\"\n\twarning \"look\"\n\tnop\n");
    let out = d.run("a.s -o -");
    assert_eq!(out.stdout, [0x4E, 0x71]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("look").count(), 1, "{stderr}");
    assert_eq!(d.ok("a.s -f prg -o o").matches("hello").count(), 1);
}

#[test]
fn errors_name_included_files_from_the_current_directory() {
    let d = Dir::new("names");
    std::fs::create_dir_all(d.0.join("x")).unwrap();
    std::fs::create_dir_all(d.0.join("y")).unwrap();
    d.write("a.s", "\tinclude \"x/c.i\"\n\tinclude \"y/c.i\"\n");
    for dir in ["x", "y"] {
        d.write(&format!("{dir}/c.i"), "\tinclude \"k.i\"\n");
        d.write(&format!("{dir}/k.i"), "\tdc.w nowhere\n");
    }
    let error = d.error("a.s -o o").replace('\\', "/");
    assert!(error.contains("x/k.i:1"), "{error}");
    assert!(error.contains("y/k.i:1"), "{error}");
}
