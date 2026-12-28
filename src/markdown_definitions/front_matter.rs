//! Shared Markdown framing and restricted YAML syntax, independent of any
//! definition schema. The body is a slice of the original UTF-8 bytes.

use super::{InspectionError, MAX_DEFINITION_BYTES};
use std::{collections::BTreeMap, str::Chars};
use yaml_rust2::{
    parser::{Event, Parser},
    scanner::{Scanner, TScalarStyle, TokenType},
};

const MAX_NESTING: usize = 64;
pub(crate) type Mapping = BTreeMap<String, Node>;

pub(crate) enum Node {
    Mapping(Mapping),
    Text(String),
    Sequence(Vec<Node>),
    True,
    False,
    One,
    Other,
}

impl Node {
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

pub(super) fn parse(raw: &[u8]) -> Result<(Mapping, &str), InspectionError> {
    if raw.len() > MAX_DEFINITION_BYTES {
        return Err(InspectionError::TooLarge);
    }
    let text = std::str::from_utf8(raw).map_err(|_| InspectionError::Framing)?;
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or(InspectionError::Framing)?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let next = offset + line.len();
        if matches!(line, "---\n" | "---\r\n") {
            let body = &rest[next..];
            if body.trim().is_empty() {
                return Err(InspectionError::Framing);
            }
            return Ok((parse_yaml(&rest[..offset])?, body));
        }
        offset = next;
    }
    Err(InspectionError::Framing)
}

pub(crate) fn parse_yaml(header: &str) -> Result<Mapping, InspectionError> {
    // In particular a literal NUL must never become the scanner's input-end
    // sentinel. Use the YAML 1.2 printable character range before scanning.
    if !header.chars().all(|c| {
        matches!(c,
            '\t' | '\n' | '\r' | '\u{20}'..='\u{7e}' | '\u{85}' | '\u{a0}'..='\u{d7ff}' |
            '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'
        )
    }) {
        return Err(InspectionError::Yaml);
    }
    // Directives for the first document are not exposed by the event parser.
    // Do not silently treat a different declared YAML version as YAML 1.2.
    let mut scanner = Scanner::new(header.chars());
    while let Some(token) = scanner.next_token().map_err(|_| InspectionError::Yaml)? {
        match token.1 {
            TokenType::StreamStart(_)
            | TokenType::DocumentEnd
            | TokenType::VersionDirective(1, 2) => {}
            TokenType::VersionDirective(..) | TokenType::TagDirective(..) => {
                return Err(InspectionError::Yaml)
            }
            _ => break,
        }
    }

    let mut parser = Parser::new_from_str(header);
    if event(&mut parser)? != Event::StreamStart || event(&mut parser)? != Event::DocumentStart {
        return Err(InspectionError::Yaml);
    }
    let Event::MappingStart(0, None) = event(&mut parser)? else {
        return Err(InspectionError::Yaml);
    };
    let fields = mapping(&mut parser, 0)?;
    if event(&mut parser)? != Event::DocumentEnd || event(&mut parser)? != Event::StreamEnd {
        return Err(InspectionError::Yaml);
    }
    Ok(fields)
}

// Pull one event at a time rather than loading a YAML tree that could resolve
// aliases or recurse below the bounds enforced here.
fn event(parser: &mut Parser<Chars<'_>>) -> Result<Event, InspectionError> {
    parser
        .next_token()
        .map(|(event, _)| event)
        .map_err(|_| InspectionError::Yaml)
}

fn mapping(parser: &mut Parser<Chars<'_>>, depth: usize) -> Result<Mapping, InspectionError> {
    let mut fields = Mapping::new();
    loop {
        let key = match event(parser)? {
            Event::MappingEnd => return Ok(fields),
            Event::Scalar(key, style, 0, None) if key != "<<" && is_text(&key, style) => key,
            _ => return Err(InspectionError::Yaml),
        };
        if fields.contains_key(&key) {
            return Err(InspectionError::Yaml);
        }
        let value = event(parser)?;
        fields.insert(key, node(parser, value, depth + 1)?);
    }
}

fn node(
    parser: &mut Parser<Chars<'_>>,
    value: Event,
    depth: usize,
) -> Result<Node, InspectionError> {
    match value {
        Event::Scalar(text, style, 0, None) => Ok(if is_text(&text, style) {
            Node::Text(text)
        } else if matches!(text.as_str(), "true" | "True" | "TRUE") {
            Node::True
        } else if matches!(text.as_str(), "false" | "False" | "FALSE") {
            Node::False
        } else if text == "1" {
            Node::One
        } else {
            Node::Other
        }),
        Event::MappingStart(0, None) if depth < MAX_NESTING => {
            mapping(parser, depth).map(Node::Mapping)
        }
        Event::SequenceStart(0, None) if depth < MAX_NESTING => {
            let mut nodes = Vec::new();
            loop {
                let value = event(parser)?;
                if value == Event::SequenceEnd {
                    return Ok(Node::Sequence(nodes));
                }
                nodes.push(node(parser, value, depth + 1)?);
            }
        }
        _ => Err(InspectionError::Yaml),
    }
}

fn is_text(s: &str, style: TScalarStyle) -> bool {
    style != TScalarStyle::Plain || !plain_is_typed(s)
}

// YAML 1.2 Core schema resolution: only nulls, booleans and numbers are
// implicitly typed. Match their spellings rather than parsing machine numbers
// (large hex/octal integers still aren't strings, and Rust accepts bare NaN).
fn plain_is_typed(s: &str) -> bool {
    if matches!(
        s,
        "" | "~"
            | "null"
            | "Null"
            | "NULL"
            | "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | ".nan"
            | ".NaN"
            | ".NAN"
    ) {
        return true;
    }
    if s.strip_prefix("0x")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_hexdigit()))
        || s.strip_prefix("0o")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|c| matches!(c, b'0'..=b'7')))
    {
        return true;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    let mantissa = if let Some((mantissa, exponent)) = unsigned.split_once(['e', 'E']) {
        if !digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)) {
            return false;
        }
        mantissa
    } else {
        unsigned
    };
    if let Some((before, after)) = mantissa.split_once('.') {
        (digits(before) && (after.is_empty() || digits(after)))
            || (before.is_empty() && digits(after))
    } else {
        digits(mantissa)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_retains_body_bytes_including_line_endings() {
        let expected = b"\r\n A\r\n---\n B\t\n";
        let raw = [b"---\r\nname: reviewer\n---\r\n", expected.as_slice()].concat();
        let (_, body) = parse(&raw).unwrap();
        assert_eq!(body.as_bytes(), expected);
    }
}
