//! Multi-disc game grouping — recognizes the disc token in a ROM name
//! ("(Disc 1)", "(Disc 1 of 2)", "[Disc1of2]", "(CD2)", "- Disc 3") so
//! the game grid can show one card per game and the section strip can
//! fan distinct games instead of three copies of the same box art.
//!
//! The group key is the name with the disc token removed, plus the
//! per-disc serial tags some sets carry ("[SLUS-00662]" on disc 1,
//! "[SLUS-00668]" on disc 2) and the ".nkit" double extension.

/// `(base title, disc number)` when `name` carries a disc token. The
/// base title is display-ready; compare groups with [`group_key`].
pub fn parse(name: &str) -> Option<(String, u32)> {
    let (start, end, disc) = find_disc_token(name)?;
    let mut base = String::with_capacity(name.len());
    base.push_str(&name[..start]);
    base.push(' ');
    base.push_str(&name[end..]);
    let base = strip_serials(&base);
    let base = base.strip_suffix(".nkit").unwrap_or(&base).to_string();
    let base = tidy(&base);
    (!base.is_empty()).then_some((base, disc))
}

/// Case-insensitive identity for grouping parsed base titles.
pub fn group_key(base: &str) -> String {
    base.to_lowercase()
}

/// Byte range of the disc token (including its enclosing brackets, or a
/// leading " - " separator when bare) and the disc number.
fn find_disc_token(name: &str) -> Option<(usize, usize, u32)> {
    let lower = name.to_ascii_lowercase();
    let b = lower.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let word = if lower[i..].starts_with("disc") || lower[i..].starts_with("disk") {
            4
        } else if lower[i..].starts_with("cd") {
            2
        } else {
            i += 1;
            continue;
        };
        let open = i.checked_sub(1).map(|p| b[p]);
        let bracketed = matches!(open, Some(b'(') | Some(b'['));
        // "CD" is too common inside titles — only bracketed "(CD2)".
        // A bare "Disc" must start a word.
        let word_start = matches!(open, None | Some(b' ') | Some(b'-') | Some(b'_'));
        if !(bracketed || (word == 4 && word_start)) {
            i += 1;
            continue;
        }
        let mut j = i + word;
        while j < b.len() && matches!(b[j], b' ' | b'_' | b'-') {
            j += 1;
        }
        let digits = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j == digits {
            i += 1;
            continue;
        }
        let disc: u32 = lower[digits..j].parse().ok()?;
        // Optional "of N" / "/N".
        let mut k = j;
        while k < b.len() && b[k] == b' ' {
            k += 1;
        }
        if lower[k..].starts_with("of") || lower[k..].starts_with('/') {
            let mut m = k + if b[k] == b'/' { 1 } else { 2 };
            while m < b.len() && b[m] == b' ' {
                m += 1;
            }
            let d = m;
            while m < b.len() && b[m].is_ascii_digit() {
                m += 1;
            }
            if m > d {
                j = m;
            }
        }
        if bracketed {
            let close = if open == Some(b'(') { b')' } else { b']' };
            if j < b.len() && b[j] == close {
                return Some((i - 1, j + 1, disc));
            }
            i += 1;
            continue;
        }
        // Bare token: swallow a " - " separator in front of it.
        let mut s = i;
        while s > 0 && matches!(b[s - 1], b' ' | b'-') {
            s -= 1;
        }
        return Some((s, j, disc));
    }
    None
}

/// Drop bracketed serial tags (`[SLUS-00662]`, `(SLES_123.45)`) — they
/// differ per disc, so they'd split one game into several groups.
fn strip_serials(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find(['[', '(']) {
        let close = if rest.as_bytes()[p] == b'[' { ']' } else { ')' };
        match rest[p + 1..].find(close) {
            Some(q) if is_serial(&rest[p + 1..p + 1 + q]) => {
                out.push_str(&rest[..p]);
                rest = &rest[p + 1 + q + 1..];
            }
            _ => {
                out.push_str(&rest[..=p]);
                rest = &rest[p + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Four letters, a `-`/`_` separator, then 5 digits (a `.` allowed).
fn is_serial(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_alphabetic)
        && matches!(b[4], b'-' | b'_')
        && b[5..].iter().all(|c| c.is_ascii_digit() || *c == b'.')
        && b[5..].iter().filter(|c| c.is_ascii_digit()).count() == 5
}

/// Collapse whitespace and drop separators/empty brackets the token
/// removal left dangling.
fn tidy(s: &str) -> String {
    let mut t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    for empty in ["()", "[]"] {
        t = t.replace(empty, "");
    }
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    t.trim_matches(|c: char| c == '-' || c == ' ').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real names from the library: every multi-disc convention groups
    /// by game, keeps the rest of the title, and reports the disc.
    #[test]
    fn parses_library_disc_names() {
        let cases = [
            ("Galerians (USA) (Disc 2)", "Galerians (USA)", 2),
            ("Metal Gear Solid (USA) (Disc 1) (v1.0)", "Metal Gear Solid (USA) (v1.0)", 1),
            ("Parasite Eve [Disc1of2] [U] [SLUS-00662]", "Parasite Eve [U]", 1),
            ("Parasite Eve [Disc2of2] [U] [SLUS-00668]", "Parasite Eve [U]", 2),
            (
                "Resident Evil - Code - Veronica X (USA) (Disc 2).nkit",
                "Resident Evil - Code - Veronica X (USA)",
                2,
            ),
            (
                "Shenmue II v1.001 (2001)(Sega)(PAL)(M4)(Disc 1 of 4)[!]",
                "Shenmue II v1.001 (2001)(Sega)(PAL)(M4) [!]",
                1,
            ),
            ("Devil May Cry 2 (Europe) (En,Fr,De,Es,It) (Disc 2)", "Devil May Cry 2 (Europe) (En,Fr,De,Es,It)", 2),
            ("Final Fantasy IX (CD3)", "Final Fantasy IX", 3),
            ("Riven - Disc 4", "Riven", 4),
        ];
        for (name, base, disc) in cases {
            assert_eq!(parse(name), Some((base.to_string(), disc)), "{name}");
        }
        // Both Parasite Eve discs share a key despite different serials.
        assert_eq!(
            group_key(&parse("Parasite Eve [Disc1of2] [U] [SLUS-00662]").unwrap().0),
            group_key(&parse("Parasite Eve [Disc2of2] [U] [SLUS-00668]").unwrap().0)
        );
    }

    #[test]
    fn single_disc_names_do_not_group() {
        for name in [
            "Gran Turismo 2 (USA) (Arcade Mode) (v1.0)",
            "Silent Hill (Europe) (En,Fr,De,Es,It)",
            "CD-i Collection",
            "Discworld (USA)",
            "Abcd 2",
        ] {
            assert_eq!(parse(name), None, "{name}");
        }
    }
}
