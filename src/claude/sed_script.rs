// Whether a `sed` script only reads: parsed command by command, and read as
// a read only when every command is understood and none can write a file,
// read another file or run a program. Does not own which words of a `sed`
// command line are scripts, or its options (turn_processing.rs:
// `claude_sed_tokens_are_read_only` for the read-only gate and
// `claude_sed_tokens_preserve_carried_checks` for a writable session's
// carried checks; both send every script here).
//
// A script is refused where it is not understood. The check this replaces
// stopped examining a command at the first character it did not know, so an
// address it could not read (`$!`, `1~2`, `/x/I`, `\%x%`) or a `{` carried a
// `w` or an `e` past it.

/// Whether every command of the sed `script` is one this check understands
/// and none can write a file, read another file or run a program.
///
/// A command is an optional address or address range, an optional `!`, and
/// a command letter. Addresses: a line number, `first~step`, `$`, `/re/` and
/// `\cREc` with any delimiter `c`, each regex optionally followed by `I` or
/// `M`; a second address of any of these or `+N` or `~N`. Commands: `{ } = d
/// D g G h H l n N p P q Q x z F`, `: b t T` with a label, `a i c` with their
/// text, `#` comments, `s` and `y`. Refused: `w W e r R`, the `s` flags `w W
/// e`, any other letter, and anything that does not parse.
///
/// Implementations of sed disagree in places on where a part of a script
/// ends. A script is read as a read only where GNU, BSD and busybox sed end
/// each part at the same character: a regex or `y` section they would end
/// differently is refused (`claude_sed_regex_end`), as are a label followed
/// by anything but a `;` or a newline, and a carriage return, which ends a
/// comment for one of them and not for the others. A character outside
/// ASCII is refused in a regex, a replacement and a `y` section: sed reads
/// those by the bytes of its locale, and in one whose characters are two
/// bytes long a byte of such a character can take the backslash or the
/// delimiter after it.
pub(crate) fn claude_sed_script_is_read_only(script: &str) -> bool {
    if script.contains('\r') {
        return false;
    }
    let chars: Vec<char> = script.chars().collect();
    let mut at = 0;
    loop {
        // Only these separate commands for every sed; any other whitespace
        // character is refused as a command that is not understood.
        while matches!(chars.get(at), Some(' ' | '\t' | '\n' | ';' | '}')) {
            at += 1;
        }
        match chars.get(at) {
            None => return true,
            // A comment runs to the end of its line.
            Some('#') => {
                while chars.get(at).is_some_and(|&c| c != '\n') {
                    at += 1;
                }
            }
            Some(_) => match claude_sed_command_end(&chars, at) {
                Some(end) => at = end,
                None => return false,
            },
        }
    }
}

/// The index just past the sed command starting at `start`, or `None` when
/// it is not understood or can write, read another file or run something.
fn claude_sed_command_end(chars: &[char], start: usize) -> Option<usize> {
    let first = claude_sed_address_end(chars, start)?;
    let mut at = first;
    // A second address only follows a first one; blanks may surround the
    // comma, as sed allows.
    let comma = claude_sed_spaces_end(chars, first);
    if first > start && chars.get(comma) == Some(&',') {
        let second = claude_sed_spaces_end(chars, comma + 1);
        at = match chars.get(second) {
            Some('+' | '~') => {
                let end = claude_sed_digits_end(chars, second + 1);
                (end > second + 1).then_some(end)?
            }
            _ => {
                let end = claude_sed_address_end(chars, second)?;
                (end > second).then_some(end)?
            }
        };
    }
    at = claude_sed_spaces_end(chars, at);
    if chars.get(at) == Some(&'!') {
        at = claude_sed_spaces_end(chars, at + 1);
    }
    let end = match *chars.get(at)? {
        // A block: its commands follow directly.
        '{' => return Some(at + 1),
        '=' | 'd' | 'D' | 'g' | 'G' | 'h' | 'H' | 'n' | 'N' | 'p' | 'P' | 'x' | 'z' | 'F' => at + 1,
        'l' | 'q' | 'Q' => claude_sed_digits_end(chars, claude_sed_spaces_end(chars, at + 1)),
        // A label ends for one sed where it runs on for another: at a `#`,
        // at a `}`, or at a blank with more after it. Only the end of the
        // script, a `;` or a newline may follow one, so that what comes next
        // is a command for none of them unless it is checked here as one.
        // `:` needs a label; a branch may have none.
        command @ (':' | 'b' | 't' | 'T') => {
            let label = claude_sed_spaces_end(chars, at + 1);
            let label_end = claude_sed_label_end(chars, label);
            if command == ':' && label_end == label {
                return None;
            }
            let end = claude_sed_spaces_end(chars, label_end);
            return matches!(chars.get(end), None | Some(';' | '\n')).then_some(end);
        }
        // The text runs to the end of the script; text over several lines
        // is refused.
        'a' | 'i' | 'c' => {
            return (!chars[at + 1..].contains(&'\n')).then_some(chars.len());
        }
        's' => {
            let delimiter = claude_sed_delimiter(chars, at + 1)?;
            let regex_end = claude_sed_regex_end(chars, at + 2, delimiter)?;
            let mut end = claude_sed_section_end(chars, regex_end, delimiter)?;
            while let Some(&flag) = chars.get(end) {
                match flag {
                    ' ' | '\t' | 'g' | 'p' | 'I' | 'i' | 'M' | 'm' | '0'..='9' => end += 1,
                    _ => break,
                }
            }
            end
        }
        // Some sed reads brackets in a `y` section as it does in a regex.
        'y' => {
            let delimiter = claude_sed_delimiter(chars, at + 1)?;
            let first_end = claude_sed_regex_end(chars, at + 2, delimiter)?;
            claude_sed_regex_end(chars, first_end, delimiter)?
        }
        // `w W e r R` and every other letter.
        _ => return None,
    };
    // Only whitespace, a separator, a block end or a comment may follow.
    let end = claude_sed_spaces_end(chars, end);
    match chars.get(end) {
        None | Some(';' | '\n' | '}' | '#') => Some(end),
        Some(_) => None,
    }
}

/// The index just past the address starting at `at`, `at` itself when there
/// is none, or `None` when it does not parse.
fn claude_sed_address_end(chars: &[char], at: usize) -> Option<usize> {
    match chars.get(at) {
        Some(c) if c.is_ascii_digit() => {
            let end = claude_sed_digits_end(chars, at);
            if chars.get(end) != Some(&'~') {
                return Some(end);
            }
            let step = claude_sed_digits_end(chars, end + 1);
            (step > end + 1).then_some(step)
        }
        Some('$') => Some(at + 1),
        Some('/') => claude_sed_regex_end(chars, at + 1, '/')
            .map(|end| claude_sed_regex_flags_end(chars, end)),
        Some('\\') => {
            let delimiter = claude_sed_delimiter(chars, at + 1)?;
            claude_sed_regex_end(chars, at + 2, delimiter)
                .map(|end| claude_sed_regex_flags_end(chars, end))
        }
        _ => Some(at),
    }
}

/// The delimiter at `at`, which may be neither a backslash nor a newline.
fn claude_sed_delimiter(chars: &[char], at: usize) -> Option<char> {
    chars
        .get(at)
        .copied()
        .filter(|&delimiter| delimiter != '\\' && delimiter != '\n')
}

/// The index just past the regex or `y` section starting at `at` and ended
/// by `delimiter`, or `None` where implementations of sed would not end it
/// at the same character. GNU sed ends it at the first delimiter no
/// backslash escapes (`claude_sed_section_end`). BSD and busybox sed step
/// over a bracket expression first, each closing one by its own rule
/// (`ClaudeSedBrackets`). Where the three differ, one of them reads the rest
/// of the script as other commands than the ones checked here, so that is
/// refused, as are a backslash or a newline inside brackets and the escapes
/// `claude_sed_section_end` refuses.
fn claude_sed_regex_end(chars: &[char], at: usize, delimiter: char) -> Option<usize> {
    let end = claude_sed_section_end(chars, at, delimiter)?;
    [
        ClaudeSedBrackets::WithClasses,
        ClaudeSedBrackets::FirstClose,
    ]
    .into_iter()
    .all(|brackets| claude_sed_bracketed_end(chars, at, delimiter, brackets) == Some(end))
    .then_some(end)
}

/// The index just past the replacement starting at `at` and ended by
/// `delimiter`: the first one no backslash escapes, brackets meaning
/// nothing. GNU sed ends a regex and a `y` section this way too. A `\c`
/// escape, which could take the delimiter as its operand, an escaped or
/// bare newline and a character outside ASCII, escaped or not, are refused.
fn claude_sed_section_end(chars: &[char], mut at: usize, delimiter: char) -> Option<usize> {
    loop {
        let c = *chars.get(at)?;
        if !c.is_ascii() {
            return None;
        }
        if c == '\\' {
            match chars.get(at + 1) {
                None | Some('c' | '\n') => return None,
                Some(escaped) if !escaped.is_ascii() => return None,
                Some(_) => at += 2,
            }
        } else if c == delimiter {
            return Some(at + 1);
        } else if c == '\n' {
            return None;
        } else {
            at += 1;
        }
    }
}

/// How a sed that reads bracket expressions closes one. Both step over a
/// leading `^` and a `]` straight after it first.
#[derive(Clone, Copy, PartialEq)]
enum ClaudeSedBrackets {
    /// BSD sed: at the next `]` outside a class such as `[:alpha:]`.
    WithClasses,
    /// busybox sed: at the next `]`. It knows no classes.
    FirstClose,
}

/// The index just past the regex or `y` section starting at `at`, as a sed
/// that closes brackets by `brackets` ends it: at the first delimiter that
/// no backslash escapes and no bracket expression holds.
fn claude_sed_bracketed_end(
    chars: &[char],
    mut at: usize,
    delimiter: char,
    brackets: ClaudeSedBrackets,
) -> Option<usize> {
    loop {
        let c = *chars.get(at)?;
        if c == '\\' {
            at += 2;
        } else if c == '[' {
            at = claude_sed_bracket_end(chars, at, brackets)?;
        } else if c == delimiter {
            return Some(at + 1);
        } else {
            at += 1;
        }
    }
}

/// The index just past the bracket expression whose `[` is at `open`, closed
/// by the rule of `brackets`; `None` when it is left unclosed or holds a
/// backslash or a newline.
fn claude_sed_bracket_end(
    chars: &[char],
    open: usize,
    brackets: ClaudeSedBrackets,
) -> Option<usize> {
    let mut at = open + 1;
    if chars.get(at) == Some(&'^') {
        at += 1;
    }
    if chars.get(at) == Some(&']') {
        at += 1;
    }
    loop {
        let c = *chars.get(at)?;
        if c == '\\' || c == '\n' {
            return None;
        }
        if c == ']' {
            return Some(at + 1);
        }
        if brackets == ClaudeSedBrackets::WithClasses
            && c == '['
            && let Some(&kind @ ('.' | ':' | '=')) = chars.get(at + 1)
        {
            // A class ends at the first `]` straight after its `kind`
            // character, the one that opens it not counted.
            let mut end = at + 3;
            loop {
                let before = *chars.get(end - 1)?;
                if before == '\\' || before == '\n' {
                    return None;
                }
                if before == kind && chars.get(end) == Some(&']') {
                    break;
                }
                end += 1;
            }
            at = end + 1;
        } else {
            at += 1;
        }
    }
}

/// The index past any `I` or `M` flags of an address regex.
fn claude_sed_regex_flags_end(chars: &[char], mut at: usize) -> usize {
    while matches!(chars.get(at), Some('I' | 'M')) {
        at += 1;
    }
    at
}

/// The index past any ASCII digits at `at`.
fn claude_sed_digits_end(chars: &[char], mut at: usize) -> usize {
    while chars.get(at).is_some_and(char::is_ascii_digit) {
        at += 1;
    }
    at
}

/// The index past any spaces or tabs at `at`.
fn claude_sed_spaces_end(chars: &[char], mut at: usize) -> usize {
    while matches!(chars.get(at), Some(' ' | '\t')) {
        at += 1;
    }
    at
}

/// The index past a label of `[A-Za-z0-9_.-]` at `at`.
fn claude_sed_label_end(chars: &[char], mut at: usize) -> usize {
    while chars
        .get(at)
        .is_some_and(|&c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        at += 1;
    }
    at
}
