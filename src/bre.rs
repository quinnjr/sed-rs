// Translation of sed regex dialects into Rust `regex` syntax.
//
// GNU sed defaults to POSIX *basic* regular expressions (BRE), where
// `\(...\)` groups, `\{m,n\}` is an interval, and bare `( ) { } + ? |`
// are literals; `-E` switches to *extended* REs (ERE), which is what the
// Rust `regex` crate speaks natively. `translate_pattern` rewrites a sed
// pattern into equivalent `regex` syntax, swapping the escaped/unescaped
// meaning of the metacharacters in BRE mode.
//
// Both modes also normalize GNU sed's character escapes — `\xHH` (hex),
// `\oNNN` (octal), and `\dNNN` (decimal) — into `\x{..}` regex syntax.

/// Parse up to `max` digits of the given radix starting at `chars[*i]`,
/// advancing `*i` past them. Returns `None` if no digit is present.
pub(crate) fn parse_digits(chars: &[char], i: &mut usize, radix: u32, max: usize) -> Option<u32> {
    let mut val: u32 = 0;
    let mut n = 0;
    while n < max {
        match chars.get(*i).and_then(|c| c.to_digit(radix)) {
            Some(d) => {
                val = val * radix + d;
                *i += 1;
                n += 1;
            }
            None => break,
        }
    }
    if n == 0 { None } else { Some(val) }
}

/// Parse the digits of a `\xHH` / `\oNNN` / `\dNNN` character escape
/// (after the letter), returning the decoded value. `None` if no digit
/// of the right radix follows.
pub(crate) fn parse_escape_value(kind: char, chars: &[char], i: &mut usize) -> Option<u32> {
    let (radix, max) = match kind {
        'x' => (16, 2),
        'o' => (8, 3),
        _ => (10, 3),
    };
    parse_digits(chars, i, radix, max)
}

/// Decode a GNU `\cX` control escape: `X` is upper-cased and its bit 6
/// flipped, so `\cA` and `\ca` are both 0x01 and `\c?` is DEL.
pub(crate) fn control_char(c: char) -> Option<u32> {
    c.is_ascii().then(|| (c.to_ascii_uppercase() as u32) ^ 0x40)
}

/// Emit a character given by numeric value outside a bracket expression.
/// Values above 0x7F are raw bytes, as in GNU sed, so they match that
/// byte rather than the Unicode scalar with the same number.
fn push_value(out: &mut String, v: u32) {
    if (0x80..=0xFF).contains(&v) {
        out.push_str(&format!("(?-u:\\x{v:02X})"));
    } else {
        out.push_str(&format!("\\x{{{v:X}}}"));
    }
}

/// Push `c` as a literal, escaping it if the regex crate would read it as
/// syntax.
fn push_literal(out: &mut String, c: char) {
    if let Some(b) = crate::raw::raw_byte(c) {
        push_value(out, u32::from(b));
        return;
    }
    let mut buf = [0u8; 4];
    out.push_str(&regex::escape(c.encode_utf8(&mut buf)));
}

/// Translate a sed regex (BRE, or ERE when `extended`) into the syntax of
/// the `regex` crate.
///
/// The pattern reaches here after the parser has decoded `\n` and
/// `\<delimiter>`. What remains is translated so the regex crate reads it
/// the way GNU sed would:
///
/// * BRE metacharacters swap meaning: `\(`, `\)`, `\{`, `\}`, `\|`, `\+`,
///   `\?` are operators and the bare characters are literals. A `*`, `\+`,
///   `\?` or `\{` with nothing to repeat is a literal.
/// * In BRE, `^` anchors only at the start of the pattern or of a
///   subexpression, and `$` only at the end or before `\)` / `\|`.
/// * GNU escapes: `\w \W \s \S \b \B`, `\<` and `\>` (word start and end),
///   `` \` `` and `\'` (start and end of the pattern space), `\n \t \r \f
///   \v \a`, `\cX`, `\dNNN`, `\oNNN`, `\xHH`. Any other escaped character
///   is that character, literally.
/// * Bracket expressions follow POSIX: see [`translate_bracket`].
#[cfg(test)]
pub(crate) fn translate_pattern(pattern: &str, extended: bool) -> String {
    translate_pattern_mode(pattern, extended, false)
}

/// [`translate_pattern`], for the `M` (multi-line) mode when `multiline`
/// is set: there, as in GNU sed, a negated bracket expression doesn't
/// match a newline (and `.` doesn't either, which the regex builder sees
/// to).
pub(crate) fn translate_pattern_mode(pattern: &str, extended: bool, multiline: bool) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    // BRE bookkeeping: `^` anchors and a leading `*` is literal only at the
    // start of the pattern or of a subexpression (after `\(` or `\|`).
    let mut at_subexpr_start = true;
    // Whether a repeatable atom precedes the current position.
    let mut prev_atom = false;

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if i + 1 < chars.len() => {
                let next = chars[i + 1];
                i += 2;
                let mut atom = true;
                match next {
                    'x' | 'o' | 'd' => match parse_escape_value(next, &chars, &mut i) {
                        Some(v) => push_value(&mut out, v),
                        // Bare `\d` keeps the Rust regex digit-class
                        // meaning; `\x`/`\o` degrade to the letter.
                        None if next == 'd' => out.push_str("\\d"),
                        None => out.push(next),
                    },
                    'c' => match chars.get(i).copied().and_then(control_char) {
                        Some(v) => {
                            i += 1;
                            push_value(&mut out, v);
                        }
                        None => out.push('c'),
                    },
                    '(' | '|' if !extended => {
                        out.push(next);
                        at_subexpr_start = true;
                        prev_atom = false;
                        continue;
                    }
                    ')' if !extended => out.push(')'),
                    '{' if !extended => {
                        if prev_atom {
                            // An interval: copy its bounds up to `\}`.
                            out.push('{');
                            while i < chars.len() && chars[i] != '\\' {
                                out.push(chars[i]);
                                i += 1;
                            }
                            // Without its `\}` the interval is left open
                            // for the regex compiler to reject.
                            if chars.get(i + 1) == Some(&'}') {
                                i += 2;
                                out.push('}');
                            }
                            atom = false;
                        } else {
                            // GNU rejects an interval with nothing to
                            // repeat; a bare `{` makes the regex crate do
                            // the same.
                            out.push('{');
                        }
                    }
                    '+' | '?' if !extended => {
                        if prev_atom {
                            out.push(next);
                            atom = false;
                        } else {
                            push_literal(&mut out, next);
                        }
                    }
                    'w' | 'W' | 's' | 'S' | 'b' | 'B' | 'n' | 't' | 'r' | 'f' | 'v' | 'a' => {
                        out.push('\\');
                        out.push(next);
                        atom = !matches!(next, 'b' | 'B');
                    }
                    '<' => {
                        out.push_str("\\b{start}");
                        atom = false;
                    }
                    '>' => {
                        out.push_str("\\b{end}");
                        atom = false;
                    }
                    '`' => {
                        out.push_str("\\A");
                        atom = false;
                    }
                    '\'' => {
                        out.push_str("\\z");
                        atom = false;
                    }
                    // Backreferences: pass through so the regex crate
                    // reports that they are unsupported.
                    '1'..='9' => {
                        out.push('\\');
                        out.push(next);
                    }
                    // Any other escaped character stands for itself.
                    other => push_literal(&mut out, other),
                }
                prev_atom = atom;
                at_subexpr_start = false;
            }
            '\\' => {
                // Trailing backslash: pass through, regex will reject it.
                out.push('\\');
                i += 1;
            }
            '\n' => {
                out.push_str("\\n");
                i += 1;
                prev_atom = true;
                at_subexpr_start = false;
            }
            '[' => {
                translate_bracket(&chars, &mut i, &mut out, multiline);
                prev_atom = true;
                at_subexpr_start = false;
            }
            '(' | ')' | '{' | '}' | '+' | '?' | '|' if !extended => {
                // Literal in BRE
                out.push('\\');
                out.push(c);
                i += 1;
                prev_atom = true;
                at_subexpr_start = false;
            }
            '^' if !extended => {
                if at_subexpr_start {
                    out.push('^');
                    prev_atom = false;
                } else {
                    out.push_str("\\^");
                    prev_atom = true;
                }
                at_subexpr_start = false;
                i += 1;
            }
            '$' if !extended => {
                // Anchor only at end of pattern or before `\)` / `\|`
                let is_anchor = matches!(
                    (chars.get(i + 1), chars.get(i + 2)),
                    (None, _) | (Some('\\'), Some(')' | '|'))
                );
                if is_anchor {
                    out.push('$');
                    prev_atom = false;
                } else {
                    out.push_str("\\$");
                    prev_atom = true;
                }
                at_subexpr_start = false;
                i += 1;
            }
            '*' if !extended && !prev_atom => {
                // A `*` with nothing to repeat is literal in BRE
                out.push_str("\\*");
                i += 1;
                prev_atom = true;
                at_subexpr_start = false;
            }
            '(' | '|' if extended => {
                out.push(c);
                i += 1;
                prev_atom = false;
                at_subexpr_start = true;
            }
            c if crate::raw::raw_byte(c).is_some() => {
                push_literal(&mut out, c);
                i += 1;
                prev_atom = true;
                at_subexpr_start = false;
            }
            _ => {
                out.push(c);
                i += 1;
                prev_atom = !matches!(c, '*' | '^') && !(extended && matches!(c, '+' | '?' | '$'));
                at_subexpr_start = false;
            }
        }
    }
    out
}

/// Translate a bracket expression starting at `chars[*i] == '['`, leaving
/// `*i` after its closing `]`.
///
/// POSIX reads a bracket expression differently from the regex crate:
///
/// * A `]` first in the list (after an optional `^`) is a member.
/// * `[:class:]` is copied; `[=c=]` and `[.c.]` become the character `c`.
/// * A `[` that doesn't open one of those is an ordinary member, and so are
///   `&`, `~` and a second `-`, which the regex crate would read as class
///   set operators.
/// * Backslash is an ordinary member, except that GNU decodes `\n`, `\t`,
///   `\r`, `\f`, `\v`, `\a`, `\cX`, `\dNNN`, `\oNNN` and `\xHH` there too.
///
/// A list holding raw bytes above 0x7F (from `\xHH` and friends) is
/// wrapped in `(?-u:...)` so it matches bytes, as in GNU sed.
fn translate_bracket(chars: &[char], i: &mut usize, out: &mut String, multiline: bool) {
    // Members that are characters go in a Unicode class; raw bytes (from
    // `\xHH` above 0x7F, or script bytes that aren't UTF-8) go in a separate
    // byte class, since one class can't hold both.
    let mut members = String::new();
    let mut bytes = String::new();
    // Whether the last member (or pending range dash) went to `bytes`.
    let mut in_bytes = false;
    let mut prev_dash = false;
    let mut negated = false;
    *i += 1;
    if chars.get(*i) == Some(&'^') {
        negated = true;
        *i += 1;
    }
    if chars.get(*i) == Some(&']') {
        members.push_str("\\]");
        *i += 1;
    }
    // Add a member: `byte` is its raw byte, if it is one; `text` is how it
    // is written in a Unicode class. A range end goes where its start went.
    let add = |members: &mut String,
               bytes: &mut String,
               in_bytes: &mut bool,
               prev_dash: bool,
               byte: Option<u8>,
               text: &str| {
        let to_bytes = if prev_dash { *in_bytes } else { byte.is_some() };
        match (to_bytes, byte) {
            (true, Some(b)) => bytes.push_str(&format!("\\x{b:02X}")),
            (true, None) => bytes.push_str(text),
            (false, Some(b)) => members.push_str(&format!("\\x{{{b:X}}}")),
            (false, None) => members.push_str(text),
        }
        *in_bytes = to_bytes;
    };
    let mut closed = false;
    while *i < chars.len() {
        let c = chars[*i];
        let mut dash = false;
        if c == '[' && matches!(chars.get(*i + 1), Some(':' | '.' | '=')) {
            let kind = chars[*i + 1];
            let start = *i + 2;
            let mut end = start;
            while end < chars.len() && !(chars[end] == kind && chars.get(end + 1) == Some(&']')) {
                end += 1;
            }
            let name: String = chars[start..end.min(chars.len())].iter().collect();
            let mut name_chars = name.chars();
            match (kind, name_chars.next(), name_chars.next()) {
                ('.' | '=', Some(single), None) => {
                    let mut text = String::new();
                    if crate::raw::raw_byte(single).is_none() {
                        let mut buf = [0u8; 4];
                        text = regex::escape(single.encode_utf8(&mut buf));
                    }
                    let byte = crate::raw::raw_byte(single);
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        byte,
                        &text,
                    );
                }
                _ => {
                    let text = format!("[{kind}{name}{kind}]");
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        &text,
                    );
                }
            }
            *i = (end + 2).min(chars.len());
        } else if c == ']' {
            *i += 1;
            closed = true;
            break;
        } else if c == '\\' {
            *i += 1;
            let next = chars.get(*i).copied();
            let value = match next {
                Some(e @ ('n' | 't' | 'r' | 'f' | 'v' | 'a')) => {
                    *i += 1;
                    let text = format!("\\{e}");
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        &text,
                    );
                    None
                }
                Some(e @ ('x' | 'o' | 'd')) => {
                    let mut j = *i + 1;
                    let v = parse_escape_value(e, chars, &mut j);
                    if v.is_some() {
                        *i = j;
                    }
                    Some(v)
                }
                Some('c') => {
                    let v = chars.get(*i + 1).copied().and_then(control_char);
                    if v.is_some() {
                        *i += 2;
                    }
                    Some(v)
                }
                Some('\\') => {
                    // `\\` is one backslash (GNU: `[\\n]` is `\` and `n`).
                    *i += 1;
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        "\\\\",
                    );
                    None
                }
                _ => {
                    // A literal backslash; what follows is read normally.
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        "\\\\",
                    );
                    None
                }
            };
            match value {
                // `\x` etc. without a valid value: a literal backslash, and
                // the letter is read as a member next.
                Some(None) => {
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        "\\\\",
                    );
                }
                Some(Some(v)) => {
                    let byte = u8::try_from(v).ok().filter(|b| *b >= 0x80);
                    let text = format!("\\x{{{v:X}}}");
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        byte,
                        &text,
                    );
                }
                None => {}
            }
        } else {
            *i += 1;
            match c {
                '[' | '&' | '~' => {
                    let text = format!("\\{c}");
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        None,
                        &text,
                    );
                }
                '-' if prev_dash => {
                    add(&mut members, &mut bytes, &mut in_bytes, true, None, "\\-");
                }
                '-' => {
                    // A range operator (or a literal at either end): it goes
                    // with the member before it.
                    if in_bytes {
                        bytes.push('-');
                    } else {
                        members.push('-');
                    }
                    dash = true;
                }
                c => {
                    let byte = crate::raw::raw_byte(c);
                    add(
                        &mut members,
                        &mut bytes,
                        &mut in_bytes,
                        prev_dash,
                        byte,
                        &c.to_string(),
                    );
                }
            }
        }
        prev_dash = dash;
    }
    if !closed {
        // Left open for the regex compiler to report.
        out.push('[');
        if negated {
            out.push('^');
        }
        out.push_str(&members);
        return;
    }
    if negated {
        // A negated class matches one whole character not listed. Bytes that
        // aren't UTF-8 never match it (as `.` doesn't), so raw-byte members
        // change nothing. In multi-line mode it doesn't match a newline.
        if multiline {
            members.push_str("\\n");
        }
        if members.is_empty() {
            out.push_str("(?s:.)");
        } else {
            out.push_str(&format!("[^{members}]"));
        }
    } else if bytes.is_empty() {
        out.push_str(&format!("[{members}]"));
    } else if members.is_empty() {
        out.push_str(&format!("(?-u:[{bytes}])"));
    } else {
        out.push_str(&format!("(?:[{members}]|(?-u:[{bytes}]))"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracket_mixes_characters_and_raw_bytes() {
        assert_eq!(
            translate_pattern(r"[é\xff]", false),
            r"(?:[é]|(?-u:[\xFF]))"
        );
        assert_eq!(translate_pattern(r"[\xe9]", false), r"(?-u:[\xE9])");
        assert_eq!(
            translate_pattern(r"[\x80-\xffa]", false),
            r"(?:[a]|(?-u:[\x80-\xFF]))"
        );
        assert_eq!(translate_pattern(r"[^\xe9]", false), "(?s:.)");
        assert_eq!(translate_pattern(r"[^a\xe9]", false), "[^a]");
    }

    #[test]
    fn multiline_negated_class_excludes_newline() {
        assert_eq!(translate_pattern_mode("[^a]", false, true), r"[^a\n]");
        assert_eq!(translate_pattern_mode(r"[^\xe9]", false, true), r"[^\n]");
        assert_eq!(translate_pattern_mode("[^a]", false, false), "[^a]");
    }

    #[test]
    fn bracket_double_backslash_is_one_backslash() {
        assert_eq!(translate_pattern(r"[\\n]", false), r"[\\n]");
        assert_eq!(translate_pattern(r"[\\t]", false), r"[\\t]");
        assert_eq!(translate_pattern(r"[\\]", false), r"[\\]");
        assert_eq!(translate_pattern(r"[\\x41]", false), r"[\\x41]");
    }

    #[test]
    fn bre_swaps_group_escapes() {
        assert_eq!(translate_pattern(r"\(a\)", false), "(a)");
        assert_eq!(translate_pattern("(a)", false), r"\(a\)");
    }

    #[test]
    fn bre_swaps_repetition_escapes() {
        assert_eq!(translate_pattern(r"a\+b\?", false), "a+b?");
        assert_eq!(translate_pattern("a+b?", false), r"a\+b\?");
        assert_eq!(translate_pattern(r"a\{2,3\}", false), "a{2,3}");
        assert_eq!(translate_pattern("a{2}", false), r"a\{2\}");
    }

    #[test]
    fn bre_alternation() {
        assert_eq!(translate_pattern(r"a\|b", false), "a|b");
        assert_eq!(translate_pattern("a|b", false), r"a\|b");
    }

    #[test]
    fn bre_anchors() {
        assert_eq!(translate_pattern("^a$", false), "^a$");
        assert_eq!(translate_pattern("a^b", false), r"a\^b");
        assert_eq!(translate_pattern("a$b", false), r"a\$b");
        assert_eq!(translate_pattern(r"\(^a$\)", false), "(^a$)");
    }

    #[test]
    fn bre_leading_star_is_literal() {
        assert_eq!(translate_pattern("*a", false), r"\*a");
        assert_eq!(translate_pattern("a*", false), "a*");
        assert_eq!(translate_pattern(r"\(*\)", false), r"(\*)");
    }

    #[test]
    fn ere_passthrough() {
        assert_eq!(translate_pattern("(a|b)+c?", true), "(a|b)+c?");
        assert_eq!(translate_pattern("a{2,3}", true), "a{2,3}");
    }

    #[test]
    fn char_escapes_both_modes() {
        assert_eq!(translate_pattern(r"\x41", false), r"\x{41}");
        assert_eq!(translate_pattern(r"\o101", false), r"\x{41}");
        assert_eq!(translate_pattern(r"\d065", false), r"\x{41}");
        assert_eq!(translate_pattern(r"\x41", true), r"\x{41}");
    }

    #[test]
    fn digit_class_preserved_without_digits() {
        assert_eq!(translate_pattern(r"\d", false), r"\d");
        assert_eq!(translate_pattern(r"\w\s", true), r"\w\s");
    }

    #[test]
    fn bracket_expression_verbatim() {
        assert_eq!(translate_pattern("[a+?(]", false), "[a+?(]");
        assert_eq!(translate_pattern("[^]a]", false), r"[^\]a]");
        assert_eq!(translate_pattern("[[:alpha:]+]", false), "[[:alpha:]+]");
    }

    #[test]
    fn bracket_backslash_before_closing_is_literal() {
        // GNU: `[\]` is a class holding a literal backslash; the `]`
        // still closes it. The regex crate would read `\]` as an
        // escaped bracket, so the backslash must be doubled.
        assert_eq!(translate_pattern(r"[\]", false), r"[\\]");
        assert_eq!(translate_pattern(r"[a\]b", false), r"[a\\]b");
        // Other in-class escapes pass through (regex handles \n, \t…)
        assert_eq!(translate_pattern(r"[\n\t]", false), r"[\n\t]");
    }
    #[test]
    fn bracket_escapes_regex_crate_syntax() {
        assert_eq!(translate_pattern("[[]", false), r"[\[]");
        assert_eq!(translate_pattern("[a&&b]", false), r"[a\&\&b]");
        assert_eq!(translate_pattern("[~]", false), r"[\~]");
        assert_eq!(translate_pattern("[!--]", false), r"[!-\-]");
        assert_eq!(translate_pattern(r"[\d]", false), r"[\\d]");
        // GNU reads `\c]` as a control character, leaving the class open.
        assert_eq!(translate_pattern(r"[\c]", false), r"[\x{1D}");
        assert_eq!(translate_pattern(r"[\x]", false), r"[\\x]");
        assert_eq!(translate_pattern("[[.a.]]", false), "[a]");
        assert_eq!(translate_pattern("[[=-=]]", false), r"[\-]");
    }

    #[test]
    fn bracket_char_escapes_and_raw_bytes() {
        assert_eq!(translate_pattern(r"[\x41]", false), r"[\x{41}]");
        assert_eq!(translate_pattern(r"[\xff]", false), r"(?-u:[\xFF])");
        assert_eq!(translate_pattern(r"[\cA]", false), r"[\x{1}]");
    }

    #[test]
    fn gnu_anchor_and_word_escapes() {
        assert_eq!(translate_pattern(r"\`a\'", false), r"\Aa\z");
        assert_eq!(translate_pattern(r"\<a\>", false), r"\b{start}a\b{end}");
        assert_eq!(translate_pattern(r"\q\A", false), "qA");
        assert_eq!(translate_pattern(r"\xff", false), r"(?-u:\xFF)");
    }

    #[test]
    fn bre_repetition_without_an_atom_is_literal() {
        assert_eq!(translate_pattern(r"\+a", false), r"\+a");
        // ...but an interval with nothing to repeat is an error (GNU).
        assert_eq!(translate_pattern(r"\{1\}", false), r"{1\}");
        assert_eq!(translate_pattern(r"a\{1,\}", false), "a{1,}");
        // Unterminated: left open so the regex compiler reports it.
        assert_eq!(translate_pattern(r"a\{1", false), "a{1");
    }

    #[test]
    fn embedded_newline_is_escaped() {
        assert_eq!(translate_pattern("a\nb", false), r"a\nb");
    }

    #[test]
    fn raw_script_bytes() {
        let pattern = crate::raw::decode(b"a\xe9[\xe9]");
        assert_eq!(
            translate_pattern(&pattern, false),
            r"a(?-u:\xE9)(?-u:[\xE9])"
        );
    }
}
