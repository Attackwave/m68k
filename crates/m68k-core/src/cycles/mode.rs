//! Operand classification for the models with full-format addressing.

use super::{Ea, classify, is_areg, is_dreg, is_index_reg, parse_number};

/// Width of a base or outer displacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Width {
    Null,
    Word,
    Long,
}

/// Memory indirection of a full-format operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Indirect {
    None,
    /// `([bd,An,Xn],od)`, also without an index.
    Pre(Width),
    /// `([bd,An],Xn,od)`.
    Post(Width),
}

/// A full-format operand, as far as the timing tables tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Full {
    /// Base is An or the PC (not suppressed).
    pub based: bool,
    pub pc: bool,
    pub index: bool,
    pub bd: Width,
    pub indirect: Indirect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Simple(Ea),
    Full(Full),
}

impl Mode {
    pub fn is_reg(self) -> bool {
        matches!(self, Mode::Simple(Ea::Dn | Ea::An))
    }

    /// Classify an operand. `None` for register lists and special registers.
    pub fn parse(op: &str) -> Option<Mode> {
        let s: String = op
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if let Some(full) = parse_full(&s) {
            return Some(Mode::Full(full));
        }
        // The 68000 classifier knows no index scale; the scale does not
        // change the time.
        let unscaled = ["*1)", "*2)", "*4)", "*8)"]
            .iter()
            .find_map(|scale| s.strip_suffix(scale))
            .map(|head| format!("{head})"));
        classify(unscaled.as_deref().unwrap_or(&s)).map(Mode::Simple)
    }
}

/// Width of a displacement: its suffix, else its value. A symbol counts as
/// a word, which is what nearly every one is.
fn width(s: &str) -> Width {
    if s.ends_with(".l") {
        return Width::Long;
    }
    // With the PC as base the number is the target, however far up it lies.
    if s.ends_with(".w") {
        return Width::Word;
    }
    let (negative, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    match parse_number(digits) {
        Some(0) if s == "0" => Width::Null,
        Some(n) if n > 0x7FFF + u32::from(negative) => Width::Long,
        _ => Width::Word,
    }
}

/// `true` for a literal that the eight bits of the brief format cannot hold.
fn beyond_brief(s: &str) -> bool {
    let (limit, digits) = match s.strip_prefix('-') {
        Some(rest) => (0x80, rest),
        None => (0x7F, s),
    };
    parse_number(digits).is_some_and(|n| n > limit)
}

fn is_index(s: &str) -> bool {
    is_index_reg(s.split('*').next().unwrap_or(s))
}

fn is_base(s: &str) -> bool {
    is_areg(s) || s == "pc"
}

fn is_suppressed(s: &str) -> bool {
    s == "zpc"
        || s.strip_prefix('z')
            .is_some_and(|r| is_areg(r) || is_dreg(r))
}

fn parse_full(s: &str) -> Option<Full> {
    if !s.ends_with(')') {
        return None;
    }
    if let Some(inner) = s.strip_prefix("([") {
        let (inside, outside) = inner.strip_suffix(')')?.split_once(']')?;
        let mut full = components(inside, "")?;
        let mut od = Width::Null;
        let mut post = false;
        for part in outside.split(',').filter(|p| !p.is_empty()) {
            if is_index(part) {
                post = true;
            } else if !is_suppressed(part) {
                od = width(part);
            }
        }
        full.index |= post;
        full.indirect = if post {
            Indirect::Post(od)
        } else {
            Indirect::Pre(od)
        };
        return Some(full);
    }
    let open = s.find('(')?;
    let (outer, inner) = (&s[..open], &s[open + 1..s.len() - 1]);
    if outer.contains('-') && outer.len() == 1 {
        return None; // -(An)
    }
    let parts: Vec<&str> = inner.split(',').collect();
    if !parts.iter().any(|p| is_base(p) || is_index(p)) {
        return None; // a parenthesised absolute address
    }
    let disp = parts
        .iter()
        .find(|p| !is_base(p) && !is_index(p) && !is_suppressed(p))
        .copied()
        .unwrap_or(outer);
    let full = components(inner, outer)?;
    let suffixed = disp.ends_with(".w") || disp.ends_with(".l");
    let needs_full = if !full.based {
        true
    } else if full.pc {
        // The number is the target, not the displacement: only a suffix
        // selects the full format.
        suffixed
    } else if full.index {
        suffixed || beyond_brief(disp)
    } else {
        full.bd == Width::Long
    };
    needs_full.then_some(full)
}

/// The base, index and displacement in a bracketed or parenthesised list.
fn components(list: &str, outer: &str) -> Option<Full> {
    let mut full = Full {
        based: false,
        pc: false,
        index: false,
        bd: if outer.is_empty() {
            Width::Null
        } else {
            width(outer)
        },
        indirect: Indirect::None,
    };
    for part in list.split(',').filter(|p| !p.is_empty()) {
        if is_base(part) && !full.based {
            full.based = true;
            full.pc = part == "pc";
        } else if is_index(part) {
            full.index = true;
        } else if !is_suppressed(part) {
            full.bd = width(part);
        }
    }
    Some(full)
}

/// One instruction, split and lowercased.
pub(super) struct Insn<'a> {
    pub m: &'a str,
    pub size: &'a str,
    pub ops: Vec<String>,
}

impl Insn<'_> {
    pub fn long(&self) -> bool {
        self.size == "l"
    }

    pub fn op(&self, i: usize) -> &str {
        self.ops.get(i).map_or("", String::as_str)
    }

    pub fn mode(&self, i: usize) -> Option<Mode> {
        Mode::parse(self.ops.get(i)?)
    }

    /// The operand without a bit field's `{offset:width}`.
    pub fn field_mode(&self, i: usize) -> Option<Mode> {
        Mode::parse(self.op(i).split('{').next()?)
    }

    /// Whether the bit field in memory operand `i` spans five bytes, which
    /// is known when offset and width are literals.
    pub fn field_spans_five(&self, i: usize) -> Option<bool> {
        let (_, field) = self.op(i).split_once('{')?;
        let (offset, width) = field.trim_end_matches('}').split_once(':')?;
        let number = |s: &str| parse_number(s.trim_start_matches('#'));
        let width = match number(width)? {
            0 => 32,
            w => w,
        };
        Some(number(offset)? % 8 + width > 32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(op: &str) -> Full {
        match Mode::parse(op) {
            Some(Mode::Full(f)) => f,
            other => panic!("{op}: {other:?}"),
        }
    }

    #[test]
    fn brief_and_plain_operands_stay_simple() {
        for (op, ea) in [
            ("(4,a0)", Ea::Disp),
            ("4(a0,d1.w*4)", Ea::Index),
            ("($7f,a0,d1.l*8)", Ea::Index),
            ("(-128,a0,d1.w)", Ea::Index),
            ("label(pc,d0.w)", Ea::PcIndex),
            ("$1234(pc)", Ea::PcDisp),
            ("-(sp)", Ea::PreDec),
            ("(sp)+", Ea::PostInc),
            ("$1234.w", Ea::AbsW),
            ("label", Ea::AbsL),
            ("#4", Ea::Imm),
        ] {
            assert_eq!(Mode::parse(op), Some(Mode::Simple(ea)), "{op}");
        }
    }

    #[test]
    fn full_format_operands() {
        assert_eq!(full("($80,a0,d1.w)").bd, Width::Word);
        assert_eq!(full("(-129,a0,d1.w)").bd, Width::Word);
        assert_eq!(full("($12345,a0)").bd, Width::Long);
        assert_eq!(full("(4.l,a0)").bd, Width::Long);
        assert!(full("(label.w,pc,d0.w)").pc);
        assert_eq!(full("($12345.w,pc,d0.w)").bd, Width::Word);
        assert!(!full("(d1.l*8)").based);
        assert_eq!(
            full("([4,a0],d1.w*4,8)").indirect,
            Indirect::Post(Width::Word)
        );
        assert_eq!(full("([a0])").indirect, Indirect::Pre(Width::Null));
        let pre = full("([$12345,a0,d1.w*4],$12345)");
        assert_eq!(
            (pre.bd, pre.indirect),
            (Width::Long, Indirect::Pre(Width::Long))
        );
    }

    #[test]
    fn bit_fields_within_four_bytes() {
        let insn = |op: &str| Insn {
            m: "bftst",
            size: "",
            ops: vec![op.to_string()],
        };
        assert_eq!(insn("(a0){#1:#5}").field_spans_five(0), Some(false));
        assert_eq!(insn("(a0){0:32}").field_spans_five(0), Some(false));
        assert_eq!(insn("(a0){1:32}").field_spans_five(0), Some(true));
        assert_eq!(insn("(a0){d0:5}").field_spans_five(0), None);
    }
}
