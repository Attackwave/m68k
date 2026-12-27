//! What a line means where it stands: conditionals around macros, constants
//! and includes, labels, and constants that depend on the final layout.

use m68k_asm::assembler::Assembler;

fn assembler(source: &str) -> (Assembler, Result<Vec<u8>, String>) {
    let mut asm = Assembler::new(0);
    let result = asm.assemble_bytes(source).map_err(|e| e.message);
    (asm, result)
}

fn bytes(source: &str) -> Vec<u8> {
    assembler(source)
        .1
        .unwrap_or_else(|e| panic!("{source}\n{e}"))
}

fn words(source: &str) -> Vec<u16> {
    bytes(source)
        .chunks(2)
        .map(|w| u16::from_be_bytes([w[0], w[1]]))
        .collect()
}

fn error(source: &str) -> String {
    let (_, result) = assembler(source);
    result.expect_err(source)
}

#[test]
fn branches_not_taken_define_nothing() {
    let choice = |a: u8| {
        format!(
            "a equ {a}\n if a\nm macro\n dc.w 1\n endm\nn equ 2\n else\nm macro\n dc.w 2\n endm\n\
             n equ 3\n endc\n m\n rept n\n dc.w 7\n endr\n"
        )
    };
    assert_eq!(words(&choice(1)), [1, 7, 7]);
    assert_eq!(words(&choice(0)), [2, 7, 7, 7]);
    // Redefinition counts from its line on, in nested calls too.
    let redefined =
        "o macro\n m\n endm\nm macro\n dc.w 1\n endm\n o\nm macro\n dc.w 2\n endm\n o\n";
    assert_eq!(words(redefined), [1, 2]);
    // The branch is known only once addresses are: no guess.
    let open =
        "l: nop\n if l=0\nm macro\n dc.w 1\n endm\n else\nm macro\n dc.w 2\n endm\n endc\n m\n";
    assert!(error(open).contains("needs an address"), "{}", error(open));
}

#[test]
fn mexit_ends_the_call_from_inside_a_conditional() {
    let source = "m macro\n ifc '\\1',''\n dc.w 1\n mexit\n endc\n dc.w \\1\n endm\n m\n m 5\n";
    assert_eq!(words(source), [1, 5]);
    let in_rept = "m macro\n rept 3\n dc.w 1\n mexit\n endr\n dc.w 2\n endm\n m\n dc.w 9\n";
    assert_eq!(words(in_rept), [1, 9]);
}

#[test]
fn macro_parameters_and_labels() {
    let prefix = "m macro a,ab\n dc.w \\ab,\\a\n endm\n m 1,2\n";
    assert_eq!(words(prefix), [2, 1]);
    // A label before a call needs no colon in column 1.
    let label = "m macro\n dc.w 1\n endm\n nop\nhere m\n dc.w here\n";
    assert_eq!(words(label), [0x4E71, 1, 2]);
    // A quoted comma does not split the strings IFC compares.
    let quoted = " ifc 'a,b','a,b'\n dc.w 1\n else\n dc.w 2\n endc\n";
    assert_eq!(words(quoted), [1]);
}

#[test]
fn a_call_that_names_a_label_is_no_directive() {
    let source = "call macro\n bsr.w \\1\n endm\n call end\n nop\nend: rts\n";
    assert_eq!(words(source), [0x6100, 4, 0x4E71, 0x4E75]);
}

#[test]
fn runaway_macros_are_stopped() {
    let doubling = "m macro\n m \\1\\1\n endm\n m 1111\n";
    assert!(error(doubling).contains("runaway"));
    let endless = "m macro\n m\n endm\n m\n";
    assert!(error(endless).contains("recursion"));
}

#[test]
fn an_include_under_a_false_condition_does_not_count() {
    let dir = std::env::temp_dir().join(format!("m68k-expansion-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.i"), "x equ 5\n").unwrap();
    let mut asm = Assembler::new(0);
    asm.set_source_root(dir.clone());
    let source = " if 0\n include \"a.i\"\n endc\n include \"a.i\"\n include \"a.i\"\n dc.w x\n";
    let result = asm.assemble_bytes(source);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(result.unwrap(), [0, 5]);
}

#[test]
fn constants_keep_their_sign_and_their_place() {
    assert_eq!(
        words("n equ -4\n move.l #n/2,d0\n"),
        [0x203C, 0xFFFF, 0xFFFE]
    );
    assert_eq!(words("n equ -1\n move.w #n,d0\n"), [0x303C, 0xFFFF]);
    assert_eq!(words("n set -1\n if n<0\n dc.w 1\n endc\n"), [1]);
    // An EQU reads the SET above it, at the addresses of the final layout.
    let mut asm = Assembler::new(0);
    asm.symbols.set_optimize_absolute(true);
    let source = " bra l\n nop\nl: nop\ns set l\ne equ s\ns set 0\n dc.w e\n";
    assert_eq!(
        asm.assemble_bytes(source).unwrap(),
        [0x60, 2, 0x4E, 0x71, 0x4E, 0x71, 0, 4]
    );
}

#[test]
fn constants_and_skipped_labels_do_not_end_a_routine() {
    let source = "f: nop\n.l: nop\nc equ 1\n if 0\ng: nop\n endc\n bra.s .l\n";
    assert_eq!(words(source), [0x4E71, 0x4E71, 0x60FC]);
}

#[test]
fn an_instruction_label_is_padded_with_it() {
    let source = " dc.b 1\nl: nop\n dc.w l\n bra.w l\n";
    assert_eq!(words(source), [0x0100, 0x4E71, 2, 0x6000, 0xFFFA]);
    // A label on its own line keeps the odd address, and says so.
    let (asm, result) = assembler(" dc.b 1\nl:\n nop\n dc.w l\n");
    assert_eq!(result.unwrap(), [1, 0, 0x4E, 0x71, 0, 1]);
    assert!(asm.errors.warnings[0].message.contains("odd address"));
}

#[test]
fn a_branch_grows_again_over_an_alignment() {
    for fill in 110..140 {
        let mut asm = Assembler::new(0);
        asm.symbols.set_optimize_absolute(true);
        let source = format!(
            " bra near\nnear: nop\n bra far\n ds.b {fill}\n cnop 0,16\nfar: nop\n jsr near\n"
        );
        asm.assemble(&source)
            .unwrap_or_else(|e| panic!("{fill}: {e}"));
    }
}

#[test]
fn data_directives_default_to_words() {
    assert_eq!(
        bytes(" dc 1\n dcb 2,3\n ds 1\n dc.b 9\n"),
        [0, 1, 0, 3, 0, 3, 0, 0, 9]
    );
    assert_eq!(bytes(" dcb.b 3,1\n dc.b 2\n"), [1, 1, 1, 2]);
    assert!(error(" dcb.b 2,300\n").contains("range"));
    assert!(error("x equ 1,2\n").contains("one value"));
}

#[test]
fn a_section_that_starts_with_reserved_space_keeps_it() {
    let mut asm = Assembler::new(0);
    asm.assemble(" lea buf,a0\n rts\n section data,data\nbuf: ds.b 4\nd: dc.w $1234\n ds.b 2\n")
        .unwrap();
    let (_, data) = asm
        .sections
        .iter_sections()
        .find(|(kind, _)| kind.name() == "data")
        .unwrap();
    assert_eq!(data.to_bytes(), [0, 0, 0, 0, 0x12, 0x34]);
    assert_eq!(data.reserved_size(), 8);
}

#[test]
fn defined_sees_labels_and_only_what_came_before() {
    let loops = "rept 2\n dc.w 1\n endr\n endc\n";
    let source = format!("lab: dc.w 9\n if defined(lab)\n {loops}");
    assert_eq!(bytes(&source), [0, 9, 0, 1, 0, 1]);
    let source = " ifeq defined(x)\nx equ 1\n dc.w 5\n endc\n dc.w 7\n";
    assert_eq!(bytes(source), [0, 5, 0, 7]);
    let source = " if defined(lab)\n dc.w 5\n endc\nlab: dc.w 7\n";
    assert_eq!(bytes(source), [0, 7]);
}

#[test]
fn a_condition_on_the_location_counter_stays_open() {
    let source = " dc.b 1\n if *&1\n rept 3\n dc.b 2\n endr\n endc\n";
    assert_eq!(bytes(source), [1, 2, 2, 2]);
}

#[test]
fn local_constants_and_labels_on_conditionals_are_known() {
    let source = "one: dc.b 1\n.k equ 2\ntwo: dc.b 1\n ifd .k\n rept .k\n dc.b 3\n endr\n endc\n";
    assert_eq!(bytes(source), [1, 1, 3, 3]);
    let source = " if 1\nlab: endc\n ifd lab\n rept 2\n dc.b 3\n endr\n endc\n";
    assert_eq!(bytes(source), [3, 3]);
}

#[test]
fn structure_offsets_are_constants() {
    let source = " rsreset\nf rs.l 1\nsize rs.b 0\n if size==4\nm macro\n dc.b 1\n endm\n \
                  else\nm macro\n dc.b 2\n endm\n endc\n m\n rept size\n dc.b 3\n endr\n";
    assert_eq!(bytes(source), [1, 3, 3, 3, 3]);
}

#[test]
fn end_closes_open_conditionals() {
    assert_eq!(bytes(" if 1\n dc.b 1\n end\n endc\n"), [1]);
    assert_eq!(
        bytes("call macro\n dc.b 4\n endm\n if 1\n call\n endc\n"),
        [4]
    );
}

#[test]
fn a_branch_dropped_by_relaxation_takes_its_labels_along() {
    let source = "start: bra far\nmid: nop\n if mid-start==4\naa: dc.w 1\n else\nbb: dc.w 2\n \
                  endc\n dc.w aa\nfar: rts\n";
    let mut asm = Assembler::new(0);
    asm.set_optimize(true);
    let error = asm.assemble_bytes(source).unwrap_err();
    assert!(error.message.contains("aa"), "{}", error.message);
}
