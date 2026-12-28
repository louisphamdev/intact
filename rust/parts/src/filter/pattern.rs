//! A stored rule is written in Go's regexp syntax. The `regex` crate reads a few things in it another way, so the
//! pattern is rewritten: `\d \w \s \b` are ASCII only; `\<` `\>`, `{` that starts no count, and `[` `&` `~` inside
//! a class are literal; `\Q...\E` and octal escapes exist; `a**`, a count over 1000 and other flags are errors.

/// The same pattern for the `regex` crate, or why Go refuses it.
pub(crate) fn translate(pattern: &str) -> Result<String, String> {
    let mut out = String::with_capacity(pattern.len() + 8);
    let all: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    // The depth of a class; a POSIX class inside one is copied whole.
    let mut class = false;
    // Whether the last thing written was a repetition, which Go does not let repeat again.
    let mut repeated = false;
    // Where the flag groups just written start: a repetition after `(?i)` repeats what is before them.
    let mut flags_at = None;
    while i < all.len() {
        let c = all[i];
        let next = all.get(i + 1).copied();
        let was_repeated = std::mem::take(&mut repeated);
        let after_flags = flags_at.take();
        if c == '\\' {
            i += escape(&all[i..], class, &mut out)?;
            continue;
        }
        if class {
            match c {
                ']' => {
                    class = false;
                    out.push(c);
                }
                '[' if next == Some(':') && posix(&all[i..]).is_some() => {
                    let len = posix(&all[i..]).unwrap_or(1);
                    out.extend(&all[i..i + len]);
                    i += len;
                    continue;
                }
                '[' | '&' | '~' => out.extend(['\\', c]),
                '-' if next == Some('-') => out.push_str("-\\"),
                _ => out.push(c),
            }
            i += 1;
            continue;
        }
        match c {
            '[' => {
                class = true;
                out.push('[');
                // A first `]` (also after `^`) is a member of the class.
                if next == Some('^') {
                    out.push('^');
                    i += 1;
                }
                if all.get(i + 1) == Some(&']') {
                    out.push_str("\\]");
                    i += 1;
                }
            }
            '*' | '+' | '?' => {
                if was_repeated {
                    return Err(format!("invalid nested repetition operator: `{c}`"));
                }
                let at = after_flags.unwrap_or(out.len());
                out.insert(at, c);
                repeated = true;
                if next == Some('?') {
                    out.insert(at + 1, '?');
                    i += 1;
                }
            }
            '{' => match count(&all[i..])? {
                Some(len) => {
                    if was_repeated {
                        return Err("invalid nested repetition operator".to_owned());
                    }
                    let mut repetition: String = all[i..i + len].iter().collect();
                    i += len;
                    repeated = true;
                    if all.get(i) == Some(&'?') {
                        repetition.push('?');
                        i += 1;
                    }
                    out.insert_str(after_flags.unwrap_or(out.len()), &repetition);
                    continue;
                }
                None => out.push_str("\\{"),
            },
            '}' => out.push_str("\\}"),
            '(' if next == Some('?') => {
                let flags: String = all[i + 2..].iter().take_while(|&&c| !matches!(c, ':' | ')' | '<' | 'P')).collect();
                if !flags.chars().all(|c| "imsU-".contains(c)) {
                    return Err("invalid or unsupported Perl syntax".to_owned());
                }
                let end = i + 2 + flags.len();
                if all.get(end) == Some(&')') {
                    flags_at = Some(after_flags.unwrap_or(out.len()));
                    out.extend(&all[i..=end]);
                    i = end + 1;
                    continue;
                }
                out.push_str("(?");
                i += 1;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    Ok(out)
}

/// The length of `[:name:]` at the start.
fn posix(all: &[char]) -> Option<usize> {
    let end = all.windows(2).skip(2).position(|w| w == [':', ']'])? + 2;
    all[2..end].iter().enumerate().all(|(i, c)| c.is_ascii_lowercase() || i == 0 && *c == '^').then_some(end + 2)
}

/// The length of `{n}`, `{n,}` or `{n,m}` at the start; `None` when the brace is a literal one.
fn count(all: &[char]) -> Result<Option<usize>, String> {
    let digits = |from: usize| all.get(from..).unwrap_or(&[]).iter().take_while(|c| c.is_ascii_digit()).count();
    let number = |from: usize, len: usize| all[from..from + len].iter().collect::<String>().parse::<u32>().unwrap_or(u32::MAX);
    let first = digits(1);
    // Go reads a number with a leading zero as no number.
    if first == 0 || first > 1 && all[1] == '0' {
        return Ok(None);
    }
    let (mut at, mut most) = (1 + first, number(1, first));
    if all.get(at) == Some(&',') {
        at += 1;
        let second = digits(at);
        if second > 1 && all[at] == '0' {
            return Ok(None);
        }
        if second > 0 {
            most = most.max(number(at, second));
            at += second;
        }
    }
    if all.get(at) != Some(&'}') {
        return Ok(None);
    }
    if most > 1000 {
        return Err("invalid repeat count".to_owned());
    }
    Ok(Some(at + 1))
}

/// Writes the escape at the start of `all` and returns its length.
fn escape(all: &[char], class: bool, out: &mut String) -> Result<usize, String> {
    let Some(&c) = all.get(1) else { return Err("trailing backslash at end of expression".to_owned()) };
    let set = |plain: &str, negated: bool, out: &mut String| {
        out.push_str(if negated { "[^" } else { "[" });
        out.push_str(plain);
        out.push(']');
    };
    let literal = |c: char, out: &mut String| out.push_str(&format!("\\x{{{:x}}}", u32::from(c)));
    match c {
        'd' | 'D' => set("0-9", c == 'D', out),
        'w' | 'W' => set("0-9A-Za-z_", c == 'W', out),
        's' | 'S' => set("\\t\\n\\x0c\\r\\x20", c == 'S', out),
        'b' | 'B' if !class => out.push_str(&format!("(?-u:\\{c})")),
        'a' | 'f' | 't' | 'n' | 'r' | 'v' => out.extend(['\\', c]),
        'A' | 'z' if !class => out.extend(['\\', c]),
        'Q' if !class => {
            let mut at = 2;
            while at < all.len() && !(all[at] == '\\' && all.get(at + 1) == Some(&'E')) {
                literal(all[at], out);
                at += 1;
            }
            return Ok((at + 2).min(all.len()));
        }
        'p' | 'P' | 'x' => {
            // The name or the number goes with the escape: its braces count nothing.
            let len = match all.get(2) {
                Some('{') => all.iter().position(|&c| c == '}').map_or(all.len(), |end| end + 1),
                Some(_) => 2 + if c == 'x' { 2 } else { 1 },
                None => 2,
            };
            let len = len.min(all.len());
            out.extend(&all[..len]);
            return Ok(len);
        }
        '0'..='7' => {
            let len = all[1..].iter().take(3).take_while(|c| matches!(c, '0'..='7')).count();
            // One digit that is not 0 would be a backreference.
            if c != '0' && len < 2 {
                return Err(format!("invalid escape sequence: `\\{c}`"));
            }
            let value = all[1..1 + len].iter().fold(0, |n, d| n * 8 + (u32::from(*d) - u32::from('0')));
            literal(char::from_u32(value).unwrap_or('\0'), out);
            return Ok(1 + len);
        }
        c if c.is_ascii() && !c.is_ascii_alphanumeric() => literal(c, out),
        c => return Err(format!("invalid escape sequence: `\\{c}`")),
    }
    Ok(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_go_pattern_matches_what_it_matches_in_go() {
        for (pattern, text, want) in [
            (r"^\d+$", "١٢", false),
            (r"\bfoo\b", "éfoo", true),
            (r"^\s$", "\x0b", false),
            (r"\<id\>", "<id>", true),
            (r"{accountId}", "{accountId}", true),
            (r"a{2}", "aa", true),
            (r"a{,2}", "a{,2}", true),
            (r"[[]a]", "[a]", true),
            (r"[a&&b]", "&", true),
            (r"\Qa.b*\E$", "a.b*", true),
            (r"[[:digit:]\s]", " ", true),
            (r"[]x]", "]", true),
            (r"\101", "A", true),
            (r"[+--]", ",", true),
            (r"(?i)x-A.*?", "X-a", true),
            (r"^ab(?i)?c$", "aC", true),
        ] {
            let re = regex::bytes::Regex::new(&translate(pattern).unwrap()).unwrap_or_else(|e| panic!("{pattern}: {e}"));
            assert_eq!(re.is_match(text.as_bytes()), want, "{pattern} on {text}");
        }
        for bad in [r"a**", r"a{1001}", r"\1", r"(?x)a", r"\Z", "a\\"] {
            assert!(translate(bad).is_err(), "{bad}");
        }
    }
}
