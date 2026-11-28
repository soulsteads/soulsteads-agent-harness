//! Narrow lexical candidates for same-line Rust declaration headers.

#[derive(Clone, Copy)]
pub(super) enum Declaration {
    Function,
    Type,
    Value,
    Module,
    Macro,
}

#[derive(Default)]
pub(super) struct Lexical {
    mode: Mode,
    attribute: Attribute,
    macro_qualified: bool,
}

#[derive(Default)]
enum Mode {
    #[default]
    Code,
    Block(usize),
    Quoted,
    Raw(usize),
}

pub(super) fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name != "_"
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

// The legacy function matcher treats non-ASCII bytes as name constituents.
// Item lookups recognize Rust's non-ASCII Pattern_White_Space separators.
fn rust_space_width(bytes: &[u8]) -> usize {
    match bytes {
        [0xc2, 0x85, ..] => 2,
        [0xe2, 0x80, 0x8e | 0x8f | 0xa8 | 0xa9, ..] => 3,
        _ => 0,
    }
}

impl Declaration {
    pub(super) fn item_lexing(self) -> bool {
        !matches!(self, Self::Function)
    }

    fn name_width(self, bytes: &[u8]) -> usize {
        bytes
            .iter()
            .enumerate()
            .take_while(|&(i, &b)| {
                name_byte(b) && (!self.item_lexing() || rust_space_width(&bytes[i..]) == 0)
            })
            .count()
    }

    fn trim(self, text: &str) -> &str {
        match self {
            Self::Function => text.trim_start(),
            Self::Type | Self::Value | Self::Module | Self::Macro => text.trim_start_matches([
                ' ', '\t', '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{200e}', '\u{200f}',
                '\u{2028}', '\u{2029}',
            ]),
        }
    }

    fn word(self, text: &str) -> (&str, &str) {
        let text = self.trim(text);
        text.split_at(self.name_width(text.as_bytes()))
    }

    fn after_literal(self, tail: &[u8]) -> &[u8] {
        // Rust permits a literal suffix in macro input. A suffix such as
        // r directly before another quote belongs to the preceding literal.
        if self.item_lexing()
            && tail
                .first()
                .is_some_and(|b| name_byte(*b) && !b.is_ascii_digit())
        {
            &tail[self.name_width(tail)..]
        } else {
            tail
        }
    }
}

fn after_visibility(line: &str, kind: Declaration) -> Option<(&str, &str)> {
    let (mut prefix, mut rest) = kind.word(line);
    if prefix == "pub" {
        rest = kind.trim(rest);
        if let Some(scope) = rest.strip_prefix('(') {
            let (visibility, after) = scope.split_once(')')?;
            if !visibility
                .bytes()
                .all(|b| name_byte(b) || b == b':' || b.is_ascii_whitespace())
            {
                return None;
            }
            rest = after;
        }
        (prefix, rest) = kind.word(rest);
    }
    Some((prefix, rest))
}

fn named<'a>(rest: &'a str, name: &str, kind: Declaration) -> Option<&'a str> {
    let rest = kind.trim(rest);
    let rest = if let Some(raw) = rest.strip_prefix("r#") {
        if kind.item_lexing() && kind.trim(raw).len() != raw.len() {
            return None;
        }
        raw
    } else {
        rest
    };
    let (ident, tail) = kind.word(rest);
    (ident == name).then(|| kind.trim(tail))
}

fn function_header<'a>(mut prefix: &'a str, mut rest: &'a str, name: &str) -> bool {
    while matches!(prefix, "const" | "async" | "unsafe") {
        (prefix, rest) = Declaration::Function.word(rest);
    }
    prefix == "fn"
        && named(rest, name, Declaration::Function).is_some_and(|tail| tail.starts_with(['(', '<']))
}

fn type_header<'a>(mut prefix: &'a str, mut rest: &'a str, name: &str) -> bool {
    let qualified_trait = matches!(prefix, "unsafe" | "auto");
    if prefix == "unsafe" {
        (prefix, rest) = Declaration::Type.word(rest);
    }
    if prefix == "auto" {
        (prefix, rest) = Declaration::Type.word(rest);
    }
    if qualified_trait && prefix != "trait" {
        return false;
    }
    let suffix: &[char] = match prefix {
        "struct" => &['{', '(', ';', '<'],
        "enum" => &['{', '<'],
        "trait" => &['{', '<', ':', '='],
        "type" => &['=', '<', ':', ';'],
        _ => return false,
    };
    named(rest, name, Declaration::Type).is_some_and(|tail| {
        !tail.starts_with("::")
            && (tail.is_empty()
                || tail.starts_with("//")
                || tail.starts_with("/*")
                || tail.starts_with(suffix)
                || Declaration::Type.word(tail).0 == "where")
    })
}

fn block_step(depth: &mut usize, bytes: &[u8]) -> usize {
    if bytes.starts_with(b"/*") {
        *depth += 1;
        2
    } else if bytes.starts_with(b"*/") {
        *depth -= 1;
        2
    } else {
        1
    }
}

fn macro_trivia(mut tail: &str) -> Option<&str> {
    loop {
        tail = Declaration::Macro.trim(tail);
        let bytes = match tail.as_bytes() {
            [b'/', b'*', b'!', ..] => return None,
            [b'/', b'*', b'*', rest @ ..] if !matches!(rest.first(), Some(b'*' | b'/')) => {
                return None;
            }
            [b'/', b'*', bytes @ ..] => bytes,
            _ => return Some(tail),
        };
        let mut offset = 0;
        let mut depth = 1;
        while depth > 0 && offset < bytes.len() {
            offset += block_step(&mut depth, &bytes[offset..]);
        }
        if depth != 0 {
            return None;
        }
        tail = &tail[2 + offset..];
    }
}

fn macro_header(tail: &str, name: &str) -> bool {
    macro_trivia(tail)
        .and_then(|tail| tail.strip_prefix('!'))
        .and_then(macro_trivia)
        .and_then(|tail| named(tail, name, Declaration::Macro))
        .and_then(macro_trivia)
        .is_some_and(|tail| tail.starts_with(['{', '(', '[']))
}

fn value_tail<'a>(prefix: &str, mut rest: &'a str, name: &str) -> Option<&'a str> {
    match prefix {
        "static" => {
            let (word, tail) = Declaration::Value.word(rest);
            if word == "mut" {
                rest = tail;
            }
        }
        "const" => {}
        _ => return None,
    }
    let tail = named(rest, name, Declaration::Value)?.strip_prefix(':')?;
    if tail.starts_with(':') {
        return None;
    }
    let tail = Declaration::Value.trim(tail);
    (!tail.is_empty()
        && !tail.starts_with([';', '='])
        && (!tail.starts_with(':') || tail.starts_with("::")))
    .then_some(tail)
}

#[derive(Default)]
struct ValueTail {
    groups: usize,
    angles: usize,
}

impl ValueTail {
    // A const parameter can start its own line. Require an item terminator
    // outside ordinary delimiters and reject an enclosing generic's closing >.
    // A top-level angle operator is conservatively treated as a delimiter.
    fn step(&mut self, byte: u8, previous: Option<u8>) -> Option<bool> {
        match byte {
            b'(' | b'[' | b'{' => self.groups += 1,
            b')' | b']' | b'}' => {
                if self.groups == 0 {
                    return Some(false);
                }
                self.groups -= 1;
            }
            b'<' if self.groups == 0 => self.angles += 1,
            b'>' if self.groups == 0 && previous != Some(b'-') => {
                if self.angles == 0 {
                    return Some(false);
                }
                self.angles -= 1;
            }
            b';' if self.groups == 0 && self.angles == 0 => return Some(true),
            _ => {}
        }
        None
    }
}

pub(super) fn item_shebang(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(mut tail) = text.strip_prefix("#!") else {
        return false;
    };
    // A leading #! starts an inner attribute when its next nontrivia
    // token is [. Rust doc comments count as tokens here.
    loop {
        tail = Declaration::Type.trim(tail);
        match tail.as_bytes() {
            [b'/', b'/', b'!', ..] | [b'/', b'*', b'!', ..] => return true,
            [b'/', b'/', b'/', rest @ ..] if rest.first() != Some(&b'/') => return true,
            [b'/', b'*', b'*', rest @ ..] if !matches!(rest.first(), Some(b'*' | b'/')) => {
                return true
            }
            [b'/', b'/', ..] => {
                tail = tail.split_once('\n').map_or("", |(_, after)| after);
            }
            [b'/', b'*', bytes @ ..] => {
                let mut offset = 0;
                let mut depth = 1;
                while depth > 0 && offset < bytes.len() {
                    offset += block_step(&mut depth, &bytes[offset..]);
                }
                // The closing delimiter is ASCII, so this remains UTF-8 aligned.
                tail = &tail[2 + offset..];
            }
            _ => return !tail.starts_with('['),
        }
    }
}

fn char_literal(tail: &[u8]) -> Option<usize> {
    // A lifetime starts with the same quote. Only consume an apostrophe when
    // a single character (possibly escaped) ends in a closing quote.
    let width = match tail {
        [b'\\', b'u', b'{', rest @ ..] => {
            // Stop at the first non-escape byte. Looking for a brace anywhere
            // in the suffix rescans overlapping input on malformed escapes.
            let digits = rest
                .iter()
                .take_while(|&&b| b.is_ascii_hexdigit() || b == b'_')
                .count();
            if rest.get(digits) != Some(&b'}') {
                return None;
            }
            4 + digits
        }
        [b'\\', b'x', ..] => 4,
        [b'\\', ..] => 2,
        _ => {
            // `line` is UTF-8. Count continuation bytes of the first scalar.
            1 + tail
                .get(1..)?
                .iter()
                .take_while(|&&b| b & 0xc0 == 0x80)
                .count()
        }
    };
    (tail.get(width) == Some(&b'\'')).then_some(width + 1)
}

fn raw_identifier_suffix(bytes: &[u8]) -> usize {
    let Some(ident) = bytes.strip_prefix(b"#") else {
        return 0;
    };
    let width = Declaration::Type.name_width(ident);
    if width == 0 {
        0
    } else {
        width + 1
    }
}

fn type_lifetime_width(bytes: &[u8]) -> usize {
    let width = Declaration::Type.name_width(bytes);
    if width == 1 && bytes[0] == b'r' {
        return width + raw_identifier_suffix(&bytes[width..]);
    }
    width
}

#[derive(Clone, Copy, Default)]
enum Attribute {
    #[default]
    None,
    Hash,
    Inner,
    Body(usize),
}

impl Attribute {
    /// Track outer and inner attribute brackets only in code. The shared
    /// lexer handles quoted, raw, and comment contents before they get here.
    fn step(&mut self, byte: u8) {
        *self = match (*self, byte) {
            (Self::Body(depth), b'[') => Self::Body(depth + 1),
            (Self::Body(1), b']') => Self::None,
            (Self::Body(depth), b']') => Self::Body(depth - 1),
            (Self::Body(_), _) => return,
            (_, b'#') => Self::Hash,
            (Self::Hash, b'!') => Self::Inner,
            (Self::Hash | Self::Inner, b'[') => Self::Body(1),
            _ => Self::None,
        };
    }
}

impl Lexical {
    pub(super) fn matches(&mut self, line: &str, kind: Declaration, name: &str) -> bool {
        let mut found = false;
        let mut value_start = None;
        let module = matches!(kind, Declaration::Module);
        let macro_lookup = matches!(kind, Declaration::Macro);
        let token_lookup = module || macro_lookup;
        let in_code = matches!(self.mode, Mode::Code);
        if in_code && !token_lookup {
            if let Some((prefix, rest)) = after_visibility(line, kind) {
                match kind {
                    Declaration::Function => found = function_header(prefix, rest, name),
                    Declaration::Type => found = type_header(prefix, rest, name),
                    Declaration::Value => {
                        value_start =
                            value_tail(prefix, rest, name).map(|tail| line.len() - tail.len());
                    }
                    Declaration::Module | Declaration::Macro => {
                        unreachable!("handled after attributes")
                    }
                }
            }
        }
        let mut value = ValueTail::default();
        let mut bytes = line.as_bytes();
        while let Some((&first, rest)) = bytes.split_first() {
            let unqualified = !self.macro_qualified;
            if token_lookup
                && matches!(self.mode, Mode::Code)
                && !matches!(first, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
                && rust_space_width(bytes) == 0
                && !bytes.starts_with(b"//")
                && !bytes.starts_with(b"/*")
            {
                self.attribute.step(first);
                if macro_lookup {
                    self.macro_qualified = bytes.starts_with(b"::");
                }
            }
            if let Some(start) = value_start {
                let offset = line.len() - bytes.len();
                if offset >= start && matches!(self.mode, Mode::Code) {
                    if let Some(hit) = value.step(first, line.as_bytes()[..offset].last().copied())
                    {
                        found = hit;
                        value_start = None;
                    }
                }
            }
            match &mut self.mode {
                Mode::Code if bytes.starts_with(b"//") => break,
                Mode::Code if bytes.starts_with(b"/*") => {
                    self.mode = Mode::Block(1);
                    bytes = &bytes[2..];
                }
                Mode::Code if macro_lookup && bytes.starts_with(b"::") => bytes = &bytes[2..],
                Mode::Code if first == b'"' => {
                    self.mode = Mode::Quoted;
                    bytes = rest;
                }
                Mode::Code if first == b'\'' => {
                    bytes = match char_literal(rest) {
                        Some(width) => kind.after_literal(&rest[width..]),
                        None if kind.item_lexing() => {
                            // Keep a lifetime's name out of the following string prefix.
                            &rest[type_lifetime_width(rest)..]
                        }
                        None => rest,
                    };
                }
                Mode::Code if name_byte(first) => {
                    let width = kind.name_width(bytes);
                    if width == 0 {
                        bytes = &bytes[rust_space_width(bytes)..];
                        continue;
                    }
                    let (token, tail) = bytes.split_at(width);
                    // mod is a reserved keyword in code. Matching the token
                    // avoids depending on where visibility or attributes began.
                    if module && token == b"mod" && matches!(self.attribute, Attribute::None) {
                        let tail_text = &line[line.len() - tail.len()..];
                        found |= named(tail_text, name, kind)
                            .is_some_and(|rest| rest.starts_with([';', '{']));
                    }
                    if macro_lookup
                        && unqualified
                        && token == b"macro_rules"
                        && matches!(self.attribute, Attribute::None)
                    {
                        found |= macro_header(&line[line.len() - tail.len()..], name);
                    }
                    if kind.item_lexing() && token == b"r" {
                        let suffix = raw_identifier_suffix(tail);
                        if suffix > 0 {
                            bytes = &tail[suffix..];
                            continue;
                        }
                    }
                    let hashes = tail.iter().take_while(|&&b| b == b'#').count();
                    if matches!(token, b"r" | b"br" | b"cr") && tail.get(hashes) == Some(&b'"') {
                        self.mode = Mode::Raw(hashes);
                        bytes = &tail[hashes + 1..];
                    } else {
                        bytes = tail;
                    }
                }
                Mode::Block(depth) => {
                    bytes = &bytes[block_step(depth, bytes)..];
                    if *depth == 0 {
                        self.mode = Mode::Code;
                    }
                }
                Mode::Quoted if first == b'\\' => bytes = rest.get(1..).unwrap_or_default(),
                Mode::Quoted if first == b'"' => {
                    self.mode = Mode::Code;
                    bytes = kind.after_literal(rest);
                }
                Mode::Raw(hashes)
                    if first == b'"'
                        && rest
                            .get(..*hashes)
                            .is_some_and(|s| s.iter().all(|&b| b == b'#')) =>
                {
                    bytes = kind.after_literal(&rest[*hashes..]);
                    self.mode = Mode::Code;
                }
                _ => bytes = rest,
            }
        }
        found
    }
}
