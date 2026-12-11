//! Readers for schema files: OpenAPI (JSON), GraphQL SDL and Rust model types, each read into
//! `ConnectorMetadata` (one container per entity, one field per property, names as written).
//!
//! Every reader works in one pass with explicit stacks and refuses nesting deeper than
//! `SCHEMA_FILE_MAX_DEPTH`, so the input's size bounds the work and no input can overflow the stack.
//! Rust is read by a small token scanner rather than `syn`: `syn` recurses on every nesting level
//! (`&&&&T`, `--x`), which no size cap bounds.

use crate::{ConnectorMetadata, ContainerInfo, FieldInfo};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashSet};

/// Largest file read.
pub const SCHEMA_FILE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Most properties kept per entity; the rest are cut and the entity says so.
pub const SCHEMA_FILE_MAX_FIELDS: usize = 1000;
/// Deepest bracket nesting read.
pub const SCHEMA_FILE_MAX_DEPTH: usize = 128;
/// Most schemas one OpenAPI entity follows through `allOf` references.
const MAX_REFS_PER_ENTITY: usize = 256;
/// Longest name quoted in an error.
const ERROR_NAME_CHARS: usize = 64;

struct Prop {
    name: String,
    data_type: String,
    nullable: bool,
}

/// Name, properties, and whether the property list was cut short.
type Entity = (String, Vec<Prop>, bool);

fn check_size(src: &str) -> Result<(), String> {
    if src.len() > SCHEMA_FILE_MAX_BYTES {
        return Err(format!(
            "the file is {} bytes; at most {SCHEMA_FILE_MAX_BYTES} bytes are read",
            src.len()
        ));
    }
    Ok(())
}

fn too_deep() -> String {
    format!("nested deeper than {SCHEMA_FILE_MAX_DEPTH} levels")
}

fn quoted(name: &str) -> String {
    format!(
        "{:?}",
        name.chars().take(ERROR_NAME_CHARS).collect::<String>()
    )
}

fn opening(close: char) -> char {
    match close {
        ')' => '(',
        ']' => '[',
        _ => '{',
    }
}

fn metadata(kind: &str, label: &str, entities: Vec<Entity>, cut: bool) -> ConnectorMetadata {
    let mut truncated = cut;
    let containers = entities
        .into_iter()
        .map(|(name, mut props, cut)| {
            let fields_truncated = cut || props.len() > SCHEMA_FILE_MAX_FIELDS;
            props.truncate(SCHEMA_FILE_MAX_FIELDS);
            truncated |= fields_truncated;
            ContainerInfo {
                name,
                fields: props
                    .into_iter()
                    .map(|p| FieldInfo {
                        name: p.name,
                        data_type: p.data_type,
                        nullable: p.nullable,
                        ..Default::default()
                    })
                    .collect(),
                fields_truncated,
                ..Default::default()
            }
        })
        .collect();
    ConnectorMetadata {
        connector_type: kind.to_string(),
        label: label.to_string(),
        containers,
        truncated,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------------------------- OpenAPI

/// Entities are the named schemas under `components.schemas` that describe an object: `type: object`,
/// `properties`, or an `allOf` whose parts do. Arrays, primitives, enums and bare aliases are not.
pub fn openapi_metadata(label: &str, json: &str) -> Result<ConnectorMetadata, String> {
    check_size(json)?;
    let doc: Value = serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))?;
    if !doc.is_object() {
        return Err("not an OpenAPI document: the top level is not an object".into());
    }
    let schemas = match doc.get("components").and_then(|c| c.get("schemas")) {
        None => return Ok(metadata("openapi", label, Vec::new(), false)),
        Some(Value::Object(m)) => m,
        Some(_) => return Err("components.schemas is not an object".into()),
    };
    let mut entities = Vec::new();
    let mut cut = false;
    for (name, schema) in schemas {
        let (object, props, budget_ran_out) = resolve(schemas, name, schema);
        cut |= budget_ran_out;
        if object {
            entities.push((name.clone(), props, budget_ran_out));
        }
    }
    Ok(metadata("openapi", label, entities, cut))
}

/// Whether `schema` describes an object, its properties (its own, then each `allOf` part's, following
/// `$ref`s there, each schema once), and whether the reference budget ran out first.
fn resolve<'a>(
    schemas: &'a Map<String, Value>,
    name: &'a str,
    schema: &'a Value,
) -> (bool, Vec<Prop>, bool) {
    let mut seen: HashSet<&str> = HashSet::from([name]);
    let mut names: HashSet<&str> = HashSet::new();
    let mut props = Vec::new();
    let mut object = false;
    let mut refs = 0;
    // the schema itself is never followed through a `$ref`: an alias is not an entity
    let mut work = vec![(schema, false)];
    while let Some((s, follow)) = work.pop() {
        if let Some(r) = s.get("$ref").and_then(Value::as_str) {
            if follow {
                let target = ref_name(r).and_then(|t| schemas.get_key_value(t.as_str()));
                if let Some((k, v)) = target {
                    if seen.insert(k.as_str()) {
                        refs += 1;
                        if refs > MAX_REFS_PER_ENTITY {
                            return (object, props, true);
                        }
                        work.push((v, true));
                    }
                }
            }
            continue;
        }
        if s.get("type").and_then(Value::as_str) == Some("object") || s.get("properties").is_some()
        {
            object = true;
        }
        let required: HashSet<&str> = s
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if let Some(Value::Object(p)) = s.get("properties") {
            for (k, v) in p {
                if names.insert(k.as_str()) {
                    props.push(Prop {
                        name: k.clone(),
                        data_type: openapi_type(v),
                        nullable: !required.contains(k.as_str()) || openapi_null(v),
                    });
                }
            }
        }
        if let Some(Value::Array(parts)) = s.get("allOf") {
            work.extend(parts.iter().rev().map(|p| (p, true)));
        }
    }
    (object, props, false)
}

/// The schema a `#/components/schemas/…` reference names, JSON Pointer escapes decoded (`~1` is `/`,
/// `~0` is `~`).
fn ref_name(r: &str) -> Option<String> {
    r.strip_prefix("#/components/schemas/")
        .map(|n| n.replace("~1", "/").replace("~0", "~"))
}

/// Whether a property schema allows null itself: 3.0 `nullable: true`, a 3.1 `type` list holding
/// "null", or a `oneOf`/`anyOf` member of type "null".
fn openapi_null(v: &Value) -> bool {
    // a member's own null, one level deep (a member's union is not expanded, so the work stays bounded)
    let own = |s: &Value| {
        s.get("nullable").and_then(Value::as_bool) == Some(true)
            || match s.get("type") {
                Some(Value::String(t)) => t == "null",
                Some(Value::Array(ts)) => ts.iter().any(|t| t.as_str() == Some("null")),
                _ => false,
            }
    };
    own(v)
        || ["oneOf", "anyOf"]
            .iter()
            .any(|k| matches!(v.get(*k), Some(Value::Array(ms)) if ms.iter().any(own)))
}

fn openapi_type(v: &Value) -> String {
    if let Some(r) = v.get("$ref").and_then(Value::as_str) {
        // a reference outside this document is named whole, never fetched
        return ref_name(r).unwrap_or_else(|| r.to_string());
    }
    // a union reads like a listed type: each member, in order (one level; a member's own union is not
    // expanded, so the work stays bounded)
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(members)) = v.get(key) {
            return members
                .iter()
                .map(
                    |m| match (m.get("$ref").and_then(Value::as_str), m.get("type")) {
                        (Some(r), _) => ref_name(r).unwrap_or_else(|| r.to_string()),
                        (None, Some(Value::String(t))) => t.clone(),
                        _ => key.to_string(),
                    },
                )
                .collect::<Vec<_>>()
                .join("|");
        }
    }
    match v.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------------------------- GraphQL

#[derive(Clone, Debug, PartialEq)]
enum GTok {
    Name(String),
    Punct(char),
    Str,
    Num,
    Spread,
}

fn graphql_tokens(src: &str) -> Result<Vec<GTok>, String> {
    const BLOCK: [char; 3] = ['"', '"', '"'];
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        match ch {
            ' ' | '\t' | '\n' | '\r' | ',' | '\u{feff}' => i += 1,
            '#' => {
                while i < c.len() && c[i] != '\n' && c[i] != '\r' {
                    i += 1;
                }
            }
            '"' if c[i..].starts_with(&BLOCK) => {
                i += 3;
                loop {
                    if i >= c.len() {
                        return Err("a block string is not closed".into());
                    }
                    if c[i] == '\\' && c[i + 1..].starts_with(&BLOCK) {
                        i += 4;
                    } else if c[i..].starts_with(&BLOCK) {
                        i += 3;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push(GTok::Str);
            }
            '"' => {
                i += 1;
                loop {
                    match c.get(i) {
                        None | Some('\n' | '\r') => return Err("a string is not closed".into()),
                        Some('\\') => i += 2,
                        Some('"') => break,
                        Some(_) => i += 1,
                    }
                }
                i += 1;
                out.push(GTok::Str);
            }
            '.' if c[i..].starts_with(&['.', '.', '.']) => {
                i += 3;
                out.push(GTok::Spread);
            }
            _ if ch == '_' || ch.is_ascii_alphabetic() => {
                let s = i;
                while i < c.len() && (c[i] == '_' || c[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                out.push(GTok::Name(c[s..i].iter().collect()));
            }
            _ if ch == '-' || ch.is_ascii_digit() => {
                i += 1;
                while i < c.len()
                    && (c[i].is_ascii_alphanumeric() || matches!(c[i], '.' | '+' | '-'))
                {
                    i += 1;
                }
                out.push(GTok::Num);
            }
            '!' | '$' | '&' | '(' | ')' | '=' | ':' | '@' | '[' | ']' | '{' | '}' | '|' => {
                i += 1;
                out.push(GTok::Punct(ch));
            }
            _ => return Err(format!("unexpected character {ch:?}")),
        }
    }
    Ok(out)
}

fn gdescribe(t: Option<&GTok>) -> String {
    match t {
        None => "the end of the file".into(),
        Some(GTok::Name(n)) => format!("the name {}", quoted(n)),
        Some(GTok::Punct(c)) => format!("{c:?}"),
        Some(GTok::Str) => "a string".into(),
        Some(GTok::Num) => "a number".into(),
        Some(GTok::Spread) => "'...'".into(),
    }
}

const GRAPHQL_DEFINITIONS: &[&str] = &[
    "schema",
    "type",
    "interface",
    "enum",
    "input",
    "scalar",
    "union",
    "directive",
    "extend",
];

struct GraphQl {
    t: Vec<GTok>,
    i: usize,
}

impl GraphQl {
    fn peek(&self) -> Option<&GTok> {
        self.t.get(self.i)
    }

    fn at(&self, ch: char) -> bool {
        self.peek() == Some(&GTok::Punct(ch))
    }

    fn at_name(&self, n: &str) -> bool {
        matches!(self.peek(), Some(GTok::Name(x)) if x == n)
    }

    fn expect(&mut self, ch: char) -> Result<(), String> {
        if !self.at(ch) {
            return Err(format!("expected {ch:?}, found {}", gdescribe(self.peek())));
        }
        self.i += 1;
        Ok(())
    }

    fn name(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(GTok::Name(n)) => {
                let n = n.clone();
                self.i += 1;
                Ok(n)
            }
            other => Err(format!("expected a name, found {}", gdescribe(other))),
        }
    }

    /// Skips one bracketed group from its opening bracket, checking that the brackets match.
    fn skip_group(&mut self) -> Result<(), String> {
        let mut open = Vec::new();
        loop {
            match self.peek() {
                None => return Err("a bracket is not closed".into()),
                Some(GTok::Punct(o @ ('(' | '[' | '{'))) => {
                    open.push(*o);
                    if open.len() > SCHEMA_FILE_MAX_DEPTH {
                        return Err(too_deep());
                    }
                }
                // a closer that matches is popped by the guard and falls through
                Some(GTok::Punct(c @ (')' | ']' | '}'))) if open.pop() != Some(opening(*c)) => {
                    return Err(format!("unexpected {c:?}"));
                }
                _ => {}
            }
            self.i += 1;
            if open.is_empty() {
                return Ok(());
            }
        }
    }

    fn directives(&mut self) -> Result<(), String> {
        while self.at('@') {
            self.i += 1;
            self.name()?;
            if self.at('(') {
                self.skip_group()?;
            }
        }
        Ok(())
    }

    /// A field's type as written: `Name`, `[Name!]!` and so on.
    fn type_ref(&mut self) -> Result<String, String> {
        let mut s = String::new();
        let mut lists = 0;
        while self.at('[') {
            self.i += 1;
            lists += 1;
            if lists > SCHEMA_FILE_MAX_DEPTH {
                return Err(too_deep());
            }
            s.push('[');
        }
        s.push_str(&self.name()?);
        if self.at('!') {
            self.i += 1;
            s.push('!');
        }
        for _ in 0..lists {
            self.expect(']')?;
            s.push(']');
            if self.at('!') {
                self.i += 1;
                s.push('!');
            }
        }
        Ok(s)
    }

    /// Skips the rest of a definition this reader does not read, up to the next one.
    fn skip_definition(&mut self) -> Result<(), String> {
        loop {
            match self.peek() {
                None | Some(GTok::Str) => return Ok(()),
                Some(GTok::Name(n)) if GRAPHQL_DEFINITIONS.contains(&n.as_str()) => return Ok(()),
                Some(GTok::Punct('(' | '[' | '{')) => self.skip_group()?,
                Some(GTok::Punct(c @ (')' | ']' | '}'))) => {
                    return Err(format!("unexpected {c:?}"))
                }
                _ => self.i += 1,
            }
        }
    }

    /// `type`/`interface` from its name: implemented interfaces, directives, then the fields, if any.
    fn object(&mut self) -> Result<Entity, String> {
        let name = self.name()?;
        if self.at_name("implements") {
            // `A & B`, or the older `A, B` and `A B` (the lexer drops commas)
            self.i += 1;
            loop {
                match self.peek() {
                    Some(GTok::Punct('&')) => self.i += 1,
                    Some(GTok::Name(n)) if !GRAPHQL_DEFINITIONS.contains(&n.as_str()) => {
                        self.i += 1
                    }
                    _ => break,
                }
            }
        }
        self.directives()?;
        let mut props = Vec::new();
        if self.at('{') {
            self.i += 1;
            while !self.at('}') {
                if self.peek() == Some(&GTok::Str) {
                    self.i += 1;
                    continue;
                }
                let field = self.name()?;
                if self.at('(') {
                    self.skip_group()?;
                }
                self.expect(':')?;
                let t = self.type_ref()?;
                self.directives()?;
                props.push(Prop {
                    nullable: !t.ends_with('!'),
                    name: field,
                    data_type: t,
                });
            }
            self.i += 1;
        }
        Ok((name, props, false))
    }
}

/// Entities are the `type`s and `interface`s with fields, except the root operation types (from the
/// `schema` block, else Query, Mutation and Subscription), connections, edges and `PageInfo`.
pub fn graphql_metadata(label: &str, sdl: &str) -> Result<ConnectorMetadata, String> {
    check_size(sdl)?;
    let mut p = GraphQl {
        t: graphql_tokens(sdl)?,
        i: 0,
    };
    let mut roots: Option<BTreeSet<String>> = None;
    let mut objects = Vec::new();
    while let Some(tok) = p.peek() {
        match tok {
            GTok::Str => p.i += 1,
            GTok::Name(k) if k == "schema" => {
                p.i += 1;
                p.directives()?;
                p.expect('{')?;
                while !p.at('}') {
                    p.name()?;
                    p.expect(':')?;
                    let root = p.name()?;
                    roots.get_or_insert_with(BTreeSet::new).insert(root);
                }
                p.i += 1;
            }
            GTok::Name(k) if k == "type" || k == "interface" => {
                p.i += 1;
                objects.push(p.object()?);
            }
            GTok::Name(k) if GRAPHQL_DEFINITIONS.contains(&k.as_str()) => {
                // `extend` and its keyword, or a definition with no entities
                p.i += if k == "extend" { 2 } else { 1 };
                p.skip_definition()?;
            }
            other => {
                return Err(format!(
                    "unexpected {} at the top level",
                    gdescribe(Some(other))
                ))
            }
        }
    }
    let roots = roots.unwrap_or_else(|| {
        ["Query", "Mutation", "Subscription"]
            .map(String::from)
            .into()
    });
    let entities = objects
        .into_iter()
        .filter(|(n, props, _)| {
            !props.is_empty()
                && !roots.contains(n)
                && !n.ends_with("Connection")
                && !n.ends_with("Edge")
                && n != "PageInfo"
        })
        .collect();
    Ok(metadata("graphql", label, entities, false))
}

// ---------------------------------------------------------------------------------------------- Rust

#[derive(Clone, Debug, PartialEq)]
enum RTok {
    Ident(String),
    Lifetime(String),
    Lit(String),
    Arrow(&'static str),
    Punct(char),
}

fn word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

/// Rust tokens, with comments dropped and string, character and number literals kept whole.
fn rust_tokens(src: &str) -> Result<Vec<RTok>, String> {
    let c: Vec<char> = src.chars().collect();
    let n = c.len();
    let text = |a: usize, b: usize| c[a..b].iter().collect::<String>();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && next == Some('/') {
            while i < n && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && next == Some('*') {
            // block comments nest
            let mut depth = 0usize;
            loop {
                if i >= n {
                    return Err("a block comment is not closed".into());
                }
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if let Some(j) = raw_string_end(&c, i)? {
            out.push(RTok::Lit(text(i, j)));
            i = j;
        } else if ch == 'r' && next == Some('#') && c.get(i + 2).is_some_and(|&x| word_char(x)) {
            let s = i;
            i += 2;
            while i < n && word_char(c[i]) {
                i += 1;
            }
            out.push(RTok::Ident(text(s, i)));
        } else if ch == '"' || (ch == 'b' && next == Some('"')) {
            let s = i;
            i += if ch == 'b' { 2 } else { 1 };
            loop {
                match c.get(i) {
                    None => return Err("a string is not closed".into()),
                    Some('\\') => i += 2,
                    Some('"') => break,
                    Some(_) => i += 1,
                }
            }
            i += 1;
            out.push(RTok::Lit(text(s, i)));
        } else if ch == '\'' || (ch == 'b' && next == Some('\'')) {
            let q = if ch == 'b' { i + 1 } else { i };
            let is_char = c.get(q + 1) == Some(&'\\') || c.get(q + 2) == Some(&'\'');
            if is_char {
                let s = i;
                i = q + 1;
                loop {
                    match c.get(i) {
                        None | Some('\n') => return Err("a character literal is not closed".into()),
                        Some('\\') => i += 2,
                        Some('\'') => break,
                        Some(_) => i += 1,
                    }
                }
                i += 1;
                out.push(RTok::Lit(text(s, i)));
            } else if ch == '\'' {
                let s = i;
                i += 1;
                while i < n && word_char(c[i]) {
                    i += 1;
                }
                out.push(RTok::Lifetime(text(s, i)));
            } else {
                // `b` followed by a lone quote: an identifier, then the quote
                out.push(RTok::Ident("b".into()));
                i += 1;
            }
        } else if ch.is_ascii_digit() {
            let s = i;
            while i < n
                && (word_char(c[i])
                    || (c[i] == '.' && c.get(i + 1).is_some_and(|x| x.is_ascii_digit())))
            {
                i += 1;
            }
            out.push(RTok::Lit(text(s, i)));
        } else if word_char(ch) {
            let s = i;
            while i < n && word_char(c[i]) {
                i += 1;
            }
            out.push(RTok::Ident(text(s, i)));
        } else if (ch == '-' || ch == '=') && next == Some('>') {
            out.push(RTok::Arrow(if ch == '-' { "->" } else { "=>" }));
            i += 2;
        } else {
            out.push(RTok::Punct(ch));
            i += 1;
        }
    }
    Ok(out)
}

/// The end of a raw string (`r"…"`, `r#"…"#`, `br"…"`) starting at `i`, if one starts there.
fn raw_string_end(c: &[char], i: usize) -> Result<Option<usize>, String> {
    let mut j = match (c[i], c.get(i + 1)) {
        ('r', _) => i + 1,
        ('b', Some('r')) => i + 2,
        _ => return Ok(None),
    };
    let mut hashes = 0;
    while c.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    if c.get(j) != Some(&'"') {
        return Ok(None);
    }
    j += 1;
    loop {
        if j >= c.len() {
            return Err("a raw string is not closed".into());
        }
        if c[j] == '"' && (1..=hashes).all(|h| c.get(j + h) == Some(&'#')) {
            return Ok(Some(j + 1 + hashes));
        }
        j += 1;
    }
}

fn rdescribe(t: Option<&RTok>) -> String {
    match t {
        None => "the end of the file".into(),
        Some(RTok::Ident(s) | RTok::Lifetime(s)) => quoted(s),
        Some(RTok::Lit(_)) => "a literal".into(),
        Some(RTok::Arrow(a)) => format!("{a:?}"),
        Some(RTok::Punct(c)) => format!("{c:?}"),
    }
}

/// Skips one bracketed group from its opening bracket, checking that the brackets match.
fn skip_rust_group(t: &[RTok], mut i: usize, depth: usize) -> Result<usize, String> {
    let mut open = Vec::new();
    loop {
        match t.get(i) {
            None => return Err("a bracket is not closed".into()),
            Some(RTok::Punct(o @ ('(' | '[' | '{'))) => {
                open.push(*o);
                if depth + open.len() > SCHEMA_FILE_MAX_DEPTH {
                    return Err(too_deep());
                }
            }
            // a closer that matches is popped by the guard and falls through
            Some(RTok::Punct(c @ (')' | ']' | '}'))) if open.pop() != Some(opening(*c)) => {
                return Err(format!("unexpected {c:?}"));
            }
            _ => {}
        }
        i += 1;
        if open.is_empty() {
            return Ok(i);
        }
    }
}

/// A field's type from `i` to the `,` or `}` that ends it, as text.
fn read_rust_type(t: &[RTok], mut i: usize, depth: usize) -> Result<(usize, String), String> {
    let mut s = String::new();
    let mut angle = 0usize;
    let mut open: Vec<char> = Vec::new();
    let mut prev_word = false;
    loop {
        let tok = t
            .get(i)
            .ok_or_else(|| "a struct body is not closed".to_string())?;
        match tok {
            RTok::Punct(',' | '}') if angle == 0 && open.is_empty() => return Ok((i, s)),
            RTok::Punct('<') => angle += 1,
            RTok::Punct('>') => angle = angle.saturating_sub(1),
            RTok::Punct(o @ ('(' | '[' | '{')) => open.push(*o),
            // a closer that matches is popped by the guard and falls through
            RTok::Punct(c @ (')' | ']' | '}')) if open.pop() != Some(opening(*c)) => {
                return Err(format!("unexpected {c:?} in a field type"));
            }
            _ => {}
        }
        if depth + angle + open.len() > SCHEMA_FILE_MAX_DEPTH {
            return Err(too_deep());
        }
        let word = matches!(tok, RTok::Ident(_) | RTok::Lifetime(_) | RTok::Lit(_));
        if word && prev_word {
            s.push(' ');
        }
        match tok {
            RTok::Ident(x) | RTok::Lifetime(x) | RTok::Lit(x) => s.push_str(x),
            RTok::Arrow(a) => {
                s.push(' ');
                s.push_str(a);
                s.push(' ');
            }
            RTok::Punct(c @ (',' | ';')) => {
                s.push(*c);
                s.push(' ');
            }
            RTok::Punct(c) => s.push(*c),
        }
        prev_word = word;
        i += 1;
    }
}

/// Whether the item whose keyword is at `at` is `pub` (`pub`, `pub(crate)`, `pub(in path)`).
fn is_pub(t: &[RTok], at: usize) -> bool {
    let pub_kw = RTok::Ident("pub".into());
    match at.checked_sub(1).map(|j| &t[j]) {
        Some(tok) if *tok == pub_kw => true,
        Some(RTok::Punct(')')) => (1..=16)
            .filter_map(|back| at.checked_sub(1 + back))
            .find(|&j| t[j] == RTok::Punct('('))
            .is_some_and(|j| j > 0 && t[j - 1] == pub_kw),
        _ => false,
    }
}

/// `r#type` names the identifier `type`; tokens keep the `r#` so keywords are never matched by mistake.
fn unraw(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

fn is_option(ty: &str) -> bool {
    ty.contains('<') && ty.split('<').next().and_then(|p| p.rsplit("::").next()) == Some("Option")
}

/// The struct whose `struct` keyword is at `at`: the index to read on from, and the entity when the
/// struct is `pub`, has named fields and is not a builder. Tuple and unit structs are left to the
/// caller from their `(` or `;`.
fn read_struct(t: &[RTok], at: usize, depth: usize) -> Result<(usize, Option<Entity>), String> {
    let Some(RTok::Ident(name)) = t.get(at + 1) else {
        return Ok((at + 1, None));
    };
    let mut i = at + 2;
    let mut angle = 0usize;
    let mut where_clause = false;
    loop {
        match t.get(i) {
            None => return Err(format!("the struct {} has no body", quoted(name))),
            Some(RTok::Ident(w)) if angle == 0 && w == "where" => where_clause = true,
            Some(RTok::Punct('<')) => {
                angle += 1;
                if depth + angle > SCHEMA_FILE_MAX_DEPTH {
                    return Err(too_deep());
                }
            }
            Some(RTok::Punct('>')) => angle = angle.saturating_sub(1),
            Some(RTok::Punct('{')) if angle == 0 => break,
            Some(RTok::Punct(';')) if angle == 0 => return Ok((i, None)),
            Some(RTok::Punct('(')) if angle == 0 && !where_clause => return Ok((i, None)),
            // brackets in a where clause (`Fn(u8)`, `[T; 4]`) may hold `;` or `{`
            Some(RTok::Punct('(' | '[')) if angle == 0 => {
                i = skip_rust_group(t, i, depth)?;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    i += 1;
    let mut props = Vec::new();
    loop {
        // attributes and visibility before a field
        loop {
            match t.get(i) {
                Some(RTok::Punct('#')) => {
                    i += 1;
                    if t.get(i) == Some(&RTok::Punct('!')) {
                        i += 1;
                    }
                    i = skip_rust_group(t, i, depth + 1)?;
                }
                Some(RTok::Ident(v)) if v == "pub" => {
                    i += 1;
                    if t.get(i) == Some(&RTok::Punct('(')) {
                        i = skip_rust_group(t, i, depth + 1)?;
                    }
                }
                _ => break,
            }
        }
        match t.get(i) {
            Some(RTok::Punct('}')) => {
                i += 1;
                break;
            }
            Some(RTok::Ident(field)) => {
                if t.get(i + 1) != Some(&RTok::Punct(':')) {
                    return Err(format!("expected ':' after the field {}", quoted(field)));
                }
                let (next, ty) = read_rust_type(t, i + 2, depth + 1)?;
                props.push(Prop {
                    name: unraw(field).to_string(),
                    nullable: is_option(&ty),
                    data_type: ty,
                });
                i = next;
                if t.get(i) == Some(&RTok::Punct(',')) {
                    i += 1;
                }
            }
            other => return Err(format!("unexpected {} in a struct body", rdescribe(other))),
        }
    }
    let name = unraw(name);
    let entity =
        (is_pub(t, at) && !name.ends_with("Builder")).then(|| (name.to_string(), props, false));
    Ok((i, entity))
}

/// Entities are the `pub struct`s with named fields in the file and its inline modules (not in
/// function or impl bodies), except builders; every named field is a property.
pub fn rust_metadata(label: &str, src: &str) -> Result<ConnectorMetadata, String> {
    check_size(src)?;
    let t = rust_tokens(src)?;
    // open brackets, each with whether items are read inside it (the body of an inline `mod`)
    let mut open: Vec<(char, bool)> = Vec::new();
    let mut entities = Vec::new();
    let mut i = 0;
    while i < t.len() {
        let items = open.last().is_none_or(|o| o.1);
        match &t[i] {
            RTok::Ident(k)
                if items
                    && k == "mod"
                    && matches!(t.get(i + 1), Some(RTok::Ident(_)))
                    && t.get(i + 2) == Some(&RTok::Punct('{')) =>
            {
                open.push(('{', true));
                i += 3;
            }
            RTok::Ident(k) if items && k == "struct" => {
                let (next, entity) = read_struct(&t, i, open.len())?;
                entities.extend(entity);
                i = next;
            }
            RTok::Punct(o @ ('(' | '[' | '{')) => {
                open.push((*o, false));
                i += 1;
            }
            RTok::Punct(c @ (')' | ']' | '}')) => {
                if open.pop().map(|o| o.0) != Some(opening(*c)) {
                    return Err(format!("unexpected {c:?}"));
                }
                i += 1;
            }
            _ => i += 1,
        }
        if open.len() > SCHEMA_FILE_MAX_DEPTH {
            return Err(too_deep());
        }
    }
    if !open.is_empty() {
        return Err("a bracket is not closed".into());
    }
    Ok(metadata("rust", label, entities, false))
}
