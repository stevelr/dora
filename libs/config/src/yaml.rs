//! YAML support for dora config files, built on [saphyr].
//!
//! saphyr has no serde integration of its own, so this module provides a small
//! serde [`Deserializer`](de::Deserializer) over saphyr's node tree. It
//! reproduces the data model of `serde_yaml` 0.8 (which dora used previously,
//! and which pulled in the unmaintained `yaml-rust`), so existing config files
//! parse to the same values:
//!
//! - externally tagged enums are a single-key mapping (`{variant: value}`) or,
//!   for unit variants, a plain string. As in 0.8, a scalar tagged with a
//!   variant name (`!variant value`) also selects that variant.
//! - when the target type accepts any value (e.g. inside `#[serde(untagged)]`
//!   or `#[serde(flatten)]`), plain scalars resolve as `serde_yaml` 0.8 did:
//!   `~`/`null`, `true`/`false` (lowercase only), decimal, `0x`, `0o` and `0b`
//!   integers (but not ones with leading zeros, like `007`), and floats.
//!   Quoted scalars and scalars with a non-core tag are always strings.
//! - a field typed as a string accepts any scalar, using its source text
//!   (`name: 123` gives `"123"`).
//!
//! Differences from `serde_yaml` 0.8, all of which reject input that 0.8
//! accepted rather than change the meaning of input both accept:
//!
//! - duplicate keys in a mapping are an error (as the YAML spec requires);
//!   0.8 kept the last value for map-typed fields.
//! - alias expansion is capped (saphyr's default budget of 100,000 nodes), so
//!   "billion laughs" documents fail to load instead of exhausting memory.
//!
//! [saphyr]: https://docs.rs/saphyr
use std::{borrow::Cow, fmt};

use saphyr::{
    LoadableYamlNode, Mapping, MarkedYaml, Marker, Scalar, ScalarStyle, Tag, Yaml, YamlData,
    YamlEmitter, YamlLoader,
};
use saphyr_parser::Parser;
use serde::{
    Serialize,
    de::{self, DeserializeOwned, DeserializeSeed, IntoDeserializer, Visitor},
};

/// Error returned when parsing or emitting YAML fails.
#[derive(Debug)]
pub struct Error {
    msg: String,
    /// where in the document the error happened, e.g. `networks.10.0.0.0/24.ranges[0]`
    path: Option<String>,
    location: Option<Marker>,
}

impl Error {
    fn new(msg: impl fmt::Display) -> Self {
        Self {
            msg: msg.to_string(),
            path: None,
            location: None,
        }
    }

    /// Attach the position of `node`, unless an inner node already did.
    fn at(mut self, node: Node<'_, '_, '_>) -> Self {
        if self.location.is_none() {
            self.location = Some(node.yaml.span.start);
            let path = node.path.to_string();
            self.path = (!path.is_empty()).then_some(path);
        }
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            write!(f, "{path}: ")?;
        }
        f.write_str(&self.msg)?;
        if let Some(m) = self.location {
            // saphyr columns are 0-indexed; report them 1-indexed like lines
            write!(f, " at line {} column {}", m.line(), m.col() + 1)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self::new(msg)
    }
}

/// Deserialize a single YAML document into `T`.
///
/// # Errors
/// Fails if the input is not valid YAML, does not contain exactly one
/// document, or does not match `T`.
pub fn from_str<T: DeserializeOwned>(input: &str) -> Result<T, Error> {
    let mut parser = Parser::new_from_str(input);
    let mut loader = YamlLoader::<MarkedYaml<'_>>::default();
    // keep scalars as source text; they are resolved against the type being
    // deserialized (see module docs)
    loader.early_parse(false);
    // a ScanError's Display already includes its position
    parser.load(&mut loader, true).map_err(Error::new)?;
    if let Some(err) = loader.error() {
        return Err(Error::new(err));
    }
    let mut docs = loader.into_documents();
    let doc = match docs.len() {
        1 => docs.pop().expect("one document"),
        0 => return Err(Error::new("YAML input is empty")),
        _ => {
            return Err(Error::new(
                "YAML input contains more than one document, which is not supported",
            ));
        }
    };
    if doc.is_badvalue() {
        return Err(Error::new("YAML input is empty"));
    }
    T::deserialize(Node {
        yaml: &doc,
        path: &Path::Root,
    })
}

/// Serialize `value` as a YAML document (starting with `---`).
///
/// Enums use the same `{variant: value}` form that [`from_str`] reads.
///
/// # Errors
/// Fails if `value` cannot be represented in serde's JSON data model (e.g. a
/// map with non-scalar keys), or if emitting fails.
pub fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    let value = serde_json::to_value(value).map_err(Error::new)?;
    let doc = json_to_yaml(value);
    let mut out = String::new();
    YamlEmitter::new(&mut out).dump(&doc).map_err(Error::new)?;
    out.push('\n');
    Ok(out)
}

fn json_to_yaml(value: serde_json::Value) -> Yaml<'static> {
    use serde_json::Value as J;
    match value {
        J::Null => Yaml::Value(Scalar::Null),
        J::Bool(b) => Yaml::Value(Scalar::Boolean(b)),
        // emit the number's own text so u64 values above i64::MAX survive
        J::Number(n) => Yaml::Representation(Cow::Owned(n.to_string()), ScalarStyle::Plain, None),
        J::String(s) => Yaml::Value(Scalar::String(Cow::Owned(s))),
        J::Array(items) => Yaml::Sequence(items.into_iter().map(json_to_yaml).collect()),
        J::Object(map) => {
            let mut out = Mapping::new();
            for (k, v) in map {
                // JSON object keys are always strings; write integer keys (DHCP
                // option codes, for example) back as plain integers. Reading a
                // plain integer key into a `String` still yields the same text.
                let key = if is_plain_int(&k) {
                    Yaml::Representation(Cow::Owned(k), ScalarStyle::Plain, None)
                } else {
                    Yaml::Value(Scalar::String(Cow::Owned(k)))
                };
                out.insert(key, json_to_yaml(v));
            }
            Yaml::Mapping(out)
        }
    }
}

/// Whether `s` is the canonical text of an integer (`0`, `42`, `-7`, not `007`).
fn is_plain_int(s: &str) -> bool {
    s.parse::<i128>().is_ok_and(|n| n.to_string() == s)
}

/// Where a node sits in the document, for error messages.
enum Path<'p> {
    Root,
    Seq(&'p Path<'p>, usize),
    Map(&'p Path<'p>, Cow<'p, str>),
}

impl fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Path::Root => Ok(()),
            Path::Seq(parent, index) => write!(f, "{parent}[{index}]"),
            Path::Map(Path::Root, key) => f.write_str(key),
            Path::Map(parent, key) => write!(f, "{parent}.{key}"),
        }
    }
}

/// A scalar resolved the way `serde_yaml` 0.8 resolved it.
enum Resolved<'a> {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    I128(i128),
    U128(u128),
    F64(f64),
    Str(&'a str),
}

fn is_core(tag: &Tag) -> bool {
    tag.is_yaml_core_schema()
}

/// Resolve a scalar for a target type that accepts any value.
fn resolve<'a>(
    text: &'a str,
    style: ScalarStyle,
    tag: Option<&Tag>,
) -> Result<Resolved<'a>, Error> {
    let Some(tag) = tag else {
        return Ok(if style == ScalarStyle::Plain {
            resolve_plain(text)
        } else {
            Resolved::Str(text)
        });
    };
    if !is_core(tag) {
        return Ok(Resolved::Str(text));
    }
    let invalid = |expected: &str| {
        Error::new(format!(
            "invalid value: string {text:?}, expected {expected} (tag !!{})",
            tag.suffix
        ))
    };
    // an explicit core tag applies whatever the quoting style
    Ok(match tag.suffix.as_str() {
        "bool" => Resolved::Bool(text.parse().map_err(|_| invalid("a boolean"))?),
        "int" => Resolved::I64(text.parse().map_err(|_| invalid("an integer"))?),
        "float" => Resolved::F64(text.parse().map_err(|_| invalid("a float"))?),
        "null" => match text {
            "~" | "null" => Resolved::Null,
            _ => return Err(invalid("null")),
        },
        _ => Resolved::Str(text),
    })
}

/// `serde_yaml` 0.8's resolution of an untagged plain scalar.
fn resolve_plain(v: &str) -> Resolved<'_> {
    // an empty plain scalar (`key:`) is null
    if v.is_empty() || v == "~" || v == "null" {
        return Resolved::Null;
    }
    if v == "true" {
        return Resolved::Bool(true);
    }
    if v == "false" {
        return Resolved::Bool(false);
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        let pos = v
            .strip_prefix(prefix)
            .or_else(|| v.strip_prefix('+').and_then(|r| r.strip_prefix(prefix)));
        if let Some(Ok(n)) = pos.map(|r| u64::from_str_radix(r, radix)) {
            return Resolved::U64(n);
        }
        let neg = v.strip_prefix('-').and_then(|r| r.strip_prefix(prefix));
        if let Some(Ok(n)) = neg.map(|r| i64::from_str_radix(&format!("-{r}"), radix)) {
            return Resolved::I64(n);
        }
    }
    // leading zeros followed by digits: a string, per YAML 1.2
    let unsigned = v.trim_start_matches(['-', '+']);
    if unsigned.len() > 1
        && unsigned.starts_with('0')
        && unsigned[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return Resolved::Str(v);
    }
    if let Ok(n) = v.parse() {
        return Resolved::U64(n);
    }
    if let Ok(n) = v.parse() {
        return Resolved::U128(n);
    }
    if let Ok(n) = v.parse() {
        return Resolved::I64(n);
    }
    if let Ok(n) = v.parse() {
        return Resolved::I128(n);
    }
    match v.trim_start_matches('+') {
        ".inf" | ".Inf" | ".INF" => return Resolved::F64(f64::INFINITY),
        _ => {}
    }
    match v {
        "-.inf" | "-.Inf" | "-.INF" => return Resolved::F64(f64::NEG_INFINITY),
        ".nan" | ".NaN" | ".NAN" => return Resolved::F64(f64::NAN),
        _ => {}
    }
    if let Ok(n) = v.parse::<f64>()
        && n.is_finite()
    {
        return Resolved::F64(n);
    }
    Resolved::Str(v)
}

/// A node of the loaded document, as a serde [`Deserializer`](de::Deserializer).
#[derive(Clone, Copy)]
struct Node<'a, 'i, 'p> {
    yaml: &'a MarkedYaml<'i>,
    path: &'p Path<'p>,
}

impl<'a, 'i, 'p> Node<'a, 'i, 'p> {
    /// The node's data with any collection tag stripped (tags on collections
    /// carry no meaning for dora's config, as in `serde_yaml` 0.8).
    fn data(self) -> &'a YamlData<'i, MarkedYaml<'i>> {
        let mut node = self.yaml;
        while let YamlData::Tagged(_, inner) = &node.data {
            node = inner;
        }
        &node.data
    }

    /// The scalar's source text and tag, if this node is a scalar.
    fn scalar(self) -> Option<(&'a str, ScalarStyle, Option<&'a Tag>)> {
        match self.data() {
            YamlData::Representation(text, style, tag) => Some((text, *style, tag.as_deref())),
            // only produced with `early_parse(true)`, which we do not use
            _ => None,
        }
    }

    /// Whether this node is null, for an `Option` target.
    fn is_null(self) -> Result<bool, Error> {
        let Some((text, style, tag)) = self.scalar() else {
            return Ok(false);
        };
        match tag {
            None => Ok(style == ScalarStyle::Plain && matches!(text, "" | "~" | "null")),
            Some(tag) if is_core(tag) && tag.suffix == "null" => {
                resolve(text, style, Some(tag)).map(|_| true)
            }
            Some(_) => Ok(false),
        }
    }

    fn any<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.data() {
            YamlData::Representation(text, style, tag) => {
                match resolve(text, *style, tag.as_deref())? {
                    Resolved::Null => visitor.visit_unit(),
                    Resolved::Bool(b) => visitor.visit_bool(b),
                    Resolved::I64(n) => visitor.visit_i64(n),
                    Resolved::U64(n) => visitor.visit_u64(n),
                    Resolved::I128(n) => visitor.visit_i128(n),
                    Resolved::U128(n) => visitor.visit_u128(n),
                    Resolved::F64(n) => visitor.visit_f64(n),
                    Resolved::Str(s) => visitor.visit_str(s),
                }
            }
            YamlData::Sequence(items) => visitor.visit_seq(SeqAccess {
                iter: items.iter().enumerate(),
                path: self.path,
            }),
            YamlData::Mapping(map) => visitor.visit_map(MapAccess {
                iter: map.iter(),
                path: self.path,
                value: None,
            }),
            YamlData::Value(_) => Err(Error::new("unexpected pre-parsed YAML scalar")),
            YamlData::Tagged(..) => unreachable!("tags are stripped by Node::data"),
            YamlData::Alias(_) => Err(Error::new("unresolved YAML alias")),
            YamlData::BadValue => Err(Error::new("invalid YAML value")),
        }
    }
}

macro_rules! forward_to_any {
    ($($method:ident)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
                self.deserialize_any(visitor)
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for Node<'_, '_, '_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.any(visitor).map_err(|e| e.at(self))
    }

    forward_to_any! {
        deserialize_bool deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
        deserialize_i128 deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64
        deserialize_u128 deserialize_f32 deserialize_f64 deserialize_bytes
        deserialize_byte_buf deserialize_seq deserialize_map deserialize_unit
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.scalar() {
            Some((text, ..)) => visitor.visit_str::<Error>(text).map_err(|e| e.at(self)),
            None => self.deserialize_any(visitor),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.deserialize_str(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if self.is_null().map_err(|e| e.at(self))? {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_any(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        let result = match self.data() {
            YamlData::Representation(text, _, tag) => {
                // `!variant value`
                let tagged = tag
                    .as_deref()
                    .filter(|t| t.handle == "!")
                    .and_then(|t| variants.iter().find(|v| **v == t.suffix));
                match tagged {
                    Some(variant) => visitor.visit_enum(EnumAccess {
                        variant: Cow::Borrowed(*variant),
                        value: self,
                    }),
                    // unit variant written as a plain string
                    None => visitor.visit_enum(text.as_ref().into_deserializer()),
                }
            }
            // `{variant: value}`
            YamlData::Mapping(map) if map.len() == 1 => {
                let (variant, value) = map.iter().next().expect("one entry");
                let variant = Node {
                    yaml: variant,
                    path: self.path,
                };
                match variant.scalar() {
                    Some((name, ..)) => {
                        let path = Path::Map(self.path, Cow::Borrowed(name));
                        visitor.visit_enum(EnumAccess {
                            variant: Cow::Borrowed(name),
                            value: Node {
                                yaml: value,
                                path: &path,
                            },
                        })
                    }
                    None => Err(de::Error::invalid_type(
                        de::Unexpected::Map,
                        &"a string naming an enum variant",
                    )),
                }
            }
            YamlData::Mapping(map) => Err(de::Error::invalid_length(
                map.len(),
                &"map containing 1 entry",
            )),
            _ => Err(de::Error::invalid_type(
                de::Unexpected::Seq,
                &"string or singleton map",
            )),
        };
        result.map_err(|e| e.at(self))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_unit()
    }
}

struct SeqAccess<'a, 'i, 'p> {
    iter: std::iter::Enumerate<std::slice::Iter<'a, MarkedYaml<'i>>>,
    path: &'p Path<'p>,
}

impl<'de> de::SeqAccess<'de> for SeqAccess<'_, '_, '_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        let Some((index, item)) = self.iter.next() else {
            return Ok(None);
        };
        let path = Path::Seq(self.path, index);
        seed.deserialize(Node {
            yaml: item,
            path: &path,
        })
        .map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.len())
    }
}

struct MapAccess<'a, 'i, 'p, I> {
    iter: I,
    path: &'p Path<'p>,
    /// the value for the key most recently returned by `next_key_seed`
    value: Option<(&'a MarkedYaml<'i>, &'a MarkedYaml<'i>)>,
}

impl<'de, 'a, 'i: 'a, I> de::MapAccess<'de> for MapAccess<'a, 'i, '_, I>
where
    I: ExactSizeIterator<Item = (&'a MarkedYaml<'i>, &'a MarkedYaml<'i>)>,
{
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let Some((key, value)) = self.iter.next() else {
            return Ok(None);
        };
        self.value = Some((key, value));
        seed.deserialize(Node {
            yaml: key,
            path: self.path,
        })
        .map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        let (key, value) = self
            .value
            .take()
            .ok_or_else(|| Error::new("map value requested before its key"))?;
        let key = Node {
            yaml: key,
            path: self.path,
        };
        let name = key
            .scalar()
            .map_or(Cow::Borrowed("?"), |(t, ..)| Cow::Borrowed(t));
        let path = Path::Map(self.path, name);
        seed.deserialize(Node {
            yaml: value,
            path: &path,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.iter.len())
    }
}

struct EnumAccess<'a, 'i, 'p> {
    variant: Cow<'a, str>,
    value: Node<'a, 'i, 'p>,
}

impl<'de, 'a, 'i, 'p> de::EnumAccess<'de> for EnumAccess<'a, 'i, 'p> {
    type Error = Error;
    type Variant = Node<'a, 'i, 'p>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), Error> {
        let variant = seed.deserialize(self.variant.as_ref().into_deserializer())?;
        Ok((variant, self.value))
    }
}

impl<'de> de::VariantAccess<'de> for Node<'_, '_, '_> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        // `{variant: ~}`
        de::Deserialize::deserialize(self)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Error> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_seq(self, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        de::Deserializer::deserialize_map(self, visitor)
    }
}

#[cfg(test)]
mod tests {
    //! The expected values below were checked against `serde_yaml` 0.8.26.
    use std::collections::BTreeMap;

    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::*;

    fn any(scalar: &str) -> Value {
        from_str::<BTreeMap<String, Value>>(&format!("v: {scalar}\n")).unwrap()["v"].clone()
    }

    #[test]
    fn untyped_scalars_resolve_like_serde_yaml_08() {
        for (input, expected) in [
            ("~", json!(null)),
            ("null", json!(null)),
            ("", json!(null)),
            ("Null", json!("Null")),
            ("NULL", json!("NULL")),
            ("true", json!(true)),
            ("True", json!("True")),
            ("yes", json!("yes")),
            ("'true'", json!("true")),
            ("1", json!(1)),
            ("-1", json!(-1)),
            ("+5", json!(5)),
            ("007", json!("007")),
            ("-007", json!("-007")),
            ("0x1F", json!(31)),
            ("-0x1F", json!(-31)),
            ("0o17", json!(15)),
            ("0b101", json!(5)),
            ("1_000", json!("1_000")),
            ("18446744073709551615", json!(u64::MAX)),
            ("1.5", json!(1.5)),
            ("1e3", json!(1000.0)),
            (".inf", json!(null)), // serde_json maps non-finite floats to null
            ("inf", json!("inf")),
            ("12:30", json!("12:30")),
            ("2001:db8::1", json!("2001:db8::1")),
            ("'1'", json!("1")),
            ("!!str 5", json!("5")),
            ("!!int 5", json!(5)),
            ("!custom 5", json!("5")),
        ] {
            assert_eq!(any(input), expected, "input: {input:?}");
        }
    }

    #[derive(Deserialize, Debug, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum E {
        Unit,
        New(u32),
        Strukt { a: u8 },
    }

    #[derive(Deserialize, Debug, PartialEq, Default)]
    #[serde(default)]
    struct Typed {
        s: Option<String>,
        n: Option<u32>,
        e: Option<E>,
        l: Vec<u32>,
        m: BTreeMap<u8, String>,
    }

    fn typed(input: &str) -> Result<Typed, Error> {
        from_str(input)
    }

    #[test]
    fn strings_accept_any_scalar() {
        assert_eq!(typed("s: 123").unwrap().s.as_deref(), Some("123"));
        assert_eq!(typed("s: true").unwrap().s.as_deref(), Some("true"));
        assert_eq!(typed("s: Null").unwrap().s.as_deref(), Some("Null"));
        assert_eq!(typed("s: '~'").unwrap().s.as_deref(), Some("~"));
        assert_eq!(typed("s: ~").unwrap().s, None);
        assert_eq!(typed("s: null").unwrap().s, None);
        assert_eq!(typed("s:").unwrap().s, None);
    }

    #[test]
    fn numbers_are_not_parsed_from_quoted_strings() {
        assert_eq!(typed("n: 5").unwrap().n, Some(5));
        assert!(typed("n: '5'").is_err());
        assert!(typed("n: 5.0").is_err());
    }

    #[test]
    fn enums_use_singleton_maps() {
        assert_eq!(typed("e: unit").unwrap().e, Some(E::Unit));
        assert_eq!(typed("e: {unit: ~}").unwrap().e, Some(E::Unit));
        assert_eq!(typed("e: {new: 3}").unwrap().e, Some(E::New(3)));
        assert_eq!(
            typed("e:\n  strukt:\n    a: 1").unwrap().e,
            Some(E::Strukt { a: 1 })
        );
        assert!(typed("e: {new: 3, unit: ~}").is_err());
        assert!(typed("e: bogus").is_err());
        // as in 0.8, a scalar tagged with a variant name selects it, and the
        // tagged scalar is the (string) payload
        assert!(
            typed("e: !new 3")
                .unwrap_err()
                .to_string()
                .contains("expected u32")
        );
    }

    #[test]
    fn integer_map_keys() {
        let t = typed("m: {1: a, 43: b}").unwrap();
        assert_eq!(t.m, BTreeMap::from([(1, "a".into()), (43, "b".into())]));
        assert!(typed("m: {300: a}").is_err());
    }

    #[test]
    fn errors_name_the_path_and_position() {
        let err = typed("l: [1, 2]\ne: {new: x}").unwrap_err().to_string();
        assert_eq!(
            err,
            "e.new: invalid type: string \"x\", expected u32 at line 2 column 10"
        );
        let err = typed("l: [1, a]").unwrap_err().to_string();
        assert_eq!(
            err,
            "l[1]: invalid type: string \"a\", expected u32 at line 1 column 8"
        );
    }

    #[test]
    fn rejects_duplicate_keys() {
        assert!(typed("s: a\ns: b").is_err());
        assert!(from_str::<BTreeMap<String, u8>>("a: 1\na: 2").is_err());
    }

    #[test]
    fn rejects_multiple_or_empty_documents() {
        assert!(typed("").is_err());
        assert!(typed("---\ns: a\n---\ns: b").is_err());
    }

    #[test]
    fn rejects_alias_bombs() {
        // each level doubles the node count: 2^30 nodes if fully expanded
        let mut doc = String::from("a0: &a0 [x, x]\n");
        for i in 1..30 {
            doc.push_str(&format!("a{i}: &a{i} [*a{p}, *a{p}]\n", p = i - 1));
        }
        let err = from_str::<Value>(&doc).unwrap_err().to_string();
        assert!(err.contains("alias expansion"), "{err}");
        // small, legitimate aliases still work
        let v: Value = from_str("a: &x [1, 2]\nb: *x").unwrap();
        assert_eq!(v["b"], json!([1, 2]));
    }

    #[test]
    fn to_string_round_trips() {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct S {
            e: Vec<Ee>,
            m: BTreeMap<u8, String>,
            names: BTreeMap<String, u8>,
            big: u64,
            s: String,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        #[serde(rename_all = "snake_case")]
        enum Ee {
            Unit,
            New(u32),
        }
        let s = S {
            e: vec![Ee::Unit, Ee::New(7)],
            m: BTreeMap::from([(6, "dns".into())]),
            names: BTreeMap::from([("42".into(), 1), ("x".into(), 2)]),
            big: u64::MAX,
            s: "123".into(),
        };
        let yaml = to_string(&s).unwrap();
        assert_eq!(from_str::<S>(&yaml).unwrap(), s, "{yaml}");
    }
}
