//! Only the OpenClaw `metadata` value may use JSON5. A compact key such as
//! `always:false` can otherwise be read as a single plain YAML key, losing
//! eligibility checks. Keep the surrounding header on the strict YAML path.
use crate::markdown_definitions::{
    front_matter::{parse_yaml, Mapping, Node},
    InspectionError,
};
use serde::de::{self, Deserialize, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

pub(super) fn parse(header: &str) -> Result<Mapping, InspectionError> {
    if let Some((start, end)) = flow_range(header) {
        match json5::from_str::<Metadata>(&header[start..end]) {
            Ok(Metadata(value)) => {
                // Verify that the selected line really is the top-level
                // metadata key and the rest is still a single valid header.
                let tag = uuid::Uuid::new_v4().simple().to_string();
                let mut outer = header.to_owned();
                outer.replace_range(start..end, &format!(" '{tag}'\n"));
                let mut fields = parse_yaml(&outer)?;
                if fields.get("metadata").and_then(Node::as_str) != Some(tag.as_str()) {
                    return Err(InspectionError::Yaml);
                }
                fields.insert("metadata".into(), value);
                return Ok(fields);
            }
            // A duplicate, merge key or depth violation is final. A syntax
            // error may be ordinary YAML, e.g. {requires: {bins: [sh]}}.
            Err(e) if e.code().is_none() => return Err(InspectionError::Yaml),
            Err(_) => {}
        }
    }
    let mut fields = parse_yaml(header)?;
    if let Some(Node::Text(text)) = fields.get("metadata") {
        let Metadata(value) = json5::from_str(text).map_err(|_| InspectionError::Yaml)?;
        fields.insert("metadata".into(), value);
    }
    Ok(fields)
}

/// The top-level field and its indented continuations, including an
/// optional closing brace on its own line. No body bytes are considered.
fn flow_range(header: &str) -> Option<(usize, usize)> {
    let mut lines = header.split_inclusive('\n');
    let mut offset = 0;
    while let Some(line) = lines.next() {
        offset += line.len();
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if !matches!(key.trim_end(), "metadata" | "'metadata'" | "\"metadata\"") {
            continue;
        }
        let start = offset - rest.len();
        if !header[start..].trim_start().starts_with('{') {
            return None;
        }
        for line in lines {
            if !line.starts_with(char::is_whitespace) && !line.starts_with('}') {
                break;
            }
            offset += line.len();
        }
        return Some((start, offset));
    }
    None
}

// Read one value at a time. A generic JSON tree would merge duplicate fields
// and the JSON5 deserializer delegates its nesting limit to the visitor.
struct Metadata(Node);

impl<'de> Deserialize<'de> for Metadata {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(Level(1)).map(Self)
    }
}

#[derive(Clone, Copy)]
struct Level(usize);

impl<'de> DeserializeSeed<'de> for Level {
    type Value = Node;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Node, D::Error> {
        if self.0 > 64 {
            return Err(de::Error::custom("metadata is nested too deeply"));
        }
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Level {
    type Value = Node;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bounded JSON5 metadata with unique keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Node, A::Error> {
        let mut fields = Mapping::new();
        while let Some(key) = input.next_key::<String>()? {
            if key == "<<" || fields.contains_key(&key) {
                return Err(de::Error::custom("duplicate or merge key"));
            }
            fields.insert(key, input.next_value_seed(Level(self.0 + 1))?);
        }
        Ok(Node::Mapping(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Node, A::Error> {
        let mut nodes = Vec::new();
        while let Some(node) = input.next_element_seed(Level(self.0 + 1))? {
            nodes.push(node);
        }
        Ok(Node::Sequence(nodes))
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<Node, E> {
        Ok(Node::Text(s.to_owned()))
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Node, E> {
        Ok(if value { Node::True } else { Node::False })
    }

    fn visit_unit<E: de::Error>(self) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Node, E> {
        Ok(Node::Other)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Node, E> {
        Ok(Node::Other)
    }
}
