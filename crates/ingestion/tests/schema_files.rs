//! Readers for schema files (OpenAPI JSON, GraphQL SDL, Rust model types): what each one counts as an
//! entity and a property, and that hostile input ends in an error, never a hang, a panic or a stack overflow.

use aikoql_ingestion::{
    graphql_metadata, openapi_metadata, rust_metadata, ConnectorMetadata, SCHEMA_FILE_MAX_BYTES,
    SCHEMA_FILE_MAX_DEPTH, SCHEMA_FILE_MAX_FIELDS,
};

/// Containers and their fields, sorted, as `Entity: field, field`.
fn shape(m: &ConnectorMetadata) -> Vec<String> {
    let mut out: Vec<String> = m
        .containers
        .iter()
        .map(|c| {
            let mut f: Vec<&str> = c.fields.iter().map(|f| f.name.as_str()).collect();
            f.sort();
            format!("{}: {}", c.name, f.join(", "))
        })
        .collect();
    out.sort();
    out
}

fn field<'a>(m: &'a ConnectorMetadata, c: &str, f: &str) -> &'a aikoql_ingestion::FieldInfo {
    m.containers
        .iter()
        .find(|x| x.name == c)
        .and_then(|x| x.fields.iter().find(|y| y.name == f))
        .unwrap_or_else(|| panic!("{c}.{f} missing in {:?}", shape(m)))
}

const OPENAPI: &str = r##"{"openapi": "3.0.0", "info": {"title": "t", "version": "1"},
 "paths": {"/x": {"get": {"responses": {"200": {"description": "ok",
   "content": {"application/json": {"schema": {"type": "object", "properties": {"inline": {"type": "string"}}}}}}}}}},
 "components": {"schemas": {
  "Pet": {"type": "object", "required": ["id"], "properties": {
     "id": {"type": "integer"}, "tag": {"type": "string"}, "owner": {"$ref": "#/components/schemas/Owner"}}},
  "Owner": {"properties": {"name": {"type": "string"}}},
  "Pets": {"type": "array", "items": {"$ref": "#/components/schemas/Pet"}},
  "Code": {"type": "integer", "format": "int32"},
  "Alias": {"$ref": "#/components/schemas/Pet"},
  "Colour": {"type": "string", "enum": ["red", "blue"]},
  "NewPet": {"allOf": [{"$ref": "#/components/schemas/Owner"},
                       {"type": "object", "required": ["nick"], "properties": {"nick": {"type": "string"}}}]}
 }}}"##;

#[test]
fn openapi_entities_are_object_schemas_with_their_properties() {
    let m = openapi_metadata("pets", OPENAPI).unwrap();
    assert_eq!(m.connector_type, "openapi");
    assert_eq!(m.label, "pets");
    assert_eq!(
        shape(&m),
        ["NewPet: name, nick", "Owner: name", "Pet: id, owner, tag"],
        "arrays, primitives, string enums, aliases and inline path schemas are not entities"
    );
    assert!(!field(&m, "Pet", "id").nullable, "required");
    assert!(field(&m, "Pet", "tag").nullable, "not required");
    assert_eq!(field(&m, "Pet", "id").data_type, "integer");
    assert_eq!(
        field(&m, "Pet", "owner").data_type,
        "Owner",
        "a $ref names its schema"
    );
    assert!(
        !field(&m, "NewPet", "nick").nullable,
        "allOf keeps each part's required"
    );
    assert!(!m.truncated);
}

#[test]
fn openapi_without_named_schemas_has_no_entities() {
    for doc in [
        r#"{"openapi": "3.0.0", "paths": {}}"#,
        r#"{"openapi": "3.0.0", "components": {}}"#,
        r#"{"openapi": "3.0.0", "components": {"schemas": {}}}"#,
    ] {
        assert!(
            openapi_metadata("x", doc).unwrap().containers.is_empty(),
            "{doc}"
        );
    }
}

#[test]
fn openapi_ref_cycles_and_chains_end() {
    // A and B include each other; C is the end of a long chain of allOf refs.
    let cyc = r##"{"components": {"schemas": {
      "A": {"allOf": [{"$ref": "#/components/schemas/B"}, {"properties": {"a": {"type": "string"}}}]},
      "B": {"allOf": [{"$ref": "#/components/schemas/A"}, {"properties": {"b": {"type": "string"}}}]}}}}"##;
    let m = openapi_metadata("x", cyc).unwrap();
    assert_eq!(shape(&m), ["A: a, b", "B: a, b"]);

    let mut s = String::from(r#"{"components": {"schemas": {"#);
    for i in 0..20_000 {
        s.push_str(&format!(
            r##""S{i}": {{"allOf": [{{"$ref": "#/components/schemas/S{}"}}]}},"##,
            i + 1
        ));
    }
    s.push_str(r#""S20000": {"properties": {"z": {"type": "string"}}}}}}"#);
    // each entity follows a bounded number of references, so a long chain costs linear work, not quadratic
    let m = openapi_metadata("x", &s).unwrap();
    assert_eq!(
        field(&m, "S19900", "z").data_type,
        "string",
        "a short tail of the chain resolves"
    );
    assert!(
        m.containers.iter().all(|c| c.name != "S0"),
        "S0 is past the reference budget"
    );
    assert!(m.truncated, "a reference left unfollowed is reported");
}

#[test]
fn openapi_refuses_what_it_cannot_read() {
    for bad in [
        "",
        "not json",
        "[1, 2]",
        r#"{"components": {"schemas": []}}"#,
    ] {
        assert!(openapi_metadata("x", bad).is_err(), "{bad:?}");
    }
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    assert!(
        openapi_metadata("x", &deep).is_err(),
        "nesting past the parser's limit"
    );
    let big = format!(r#"{{"pad": "{}"}}"#, "x".repeat(SCHEMA_FILE_MAX_BYTES));
    let e = openapi_metadata("x", &big).unwrap_err();
    assert!(e.contains("bytes"), "{e}");
}

#[test]
fn openapi_caps_fields_per_entity() {
    let props: Vec<String> = (0..SCHEMA_FILE_MAX_FIELDS + 5)
        .map(|i| format!(r#""f{i:05}": {{"type": "string"}}"#))
        .collect();
    let doc = format!(
        r#"{{"components": {{"schemas": {{"Wide": {{"properties": {{{}}}}}}}}}}}"#,
        props.join(",")
    );
    let m = openapi_metadata("x", &doc).unwrap();
    let c = &m.containers[0];
    assert_eq!(c.fields.len(), SCHEMA_FILE_MAX_FIELDS);
    assert!(c.fields_truncated && m.truncated);
}

const GRAPHQL: &str = r#"
"""The schema. Braces { and } and a # inside a description are text."""
schema { query: Root mutation: Change }
# a comment with a brace {
type Root { film(id: ID = "x{"): Film  allFilms(first: Int = 10): FilmsConnection }
type Change { addFilm(title: String!): Film }
"An interface"
interface Node { id: ID! }
interface Named { name: String }
"A film"
type Film implements Node & Named @key(fields: "id") {
  id: ID!
  "the title {"
  title: String @deprecated(reason: "use } name")
  name: String
  characters(first: Int = 10, after: String): [Person!]!
}
type Person implements Node { id: ID! name: String }
type FilmsConnection { edges: [FilmsEdge] pageInfo: PageInfo! }
type FilmsEdge { node: Film cursor: String! }
type PageInfo { hasNextPage: Boolean! }
enum Episode { NEWHOPE EMPIRE }
scalar Date
union Thing = Film | Person
input FilmInput { title: String }
directive @key(fields: String!) on OBJECT
type Empty
"#;

#[test]
fn graphql_entities_are_types_and_interfaces_with_fields() {
    let m = graphql_metadata("swapi", GRAPHQL).unwrap();
    assert_eq!(m.connector_type, "graphql");
    assert_eq!(
        shape(&m),
        [
            "Film: characters, id, name, title",
            "Named: name",
            "Node: id",
            "Person: id, name",
        ],
        "root operation types, connections, edges, PageInfo, enums, scalars, unions, inputs and \
         field-less types are not entities"
    );
    assert_eq!(field(&m, "Film", "characters").data_type, "[Person!]!");
    assert!(!field(&m, "Film", "id").nullable);
    assert!(field(&m, "Film", "title").nullable);
    assert!(!field(&m, "Film", "characters").nullable);
}

#[test]
fn graphql_default_root_names_without_a_schema_block() {
    let sdl = "type Query { a: Int } type Mutation { b: Int } type Subscription { c: Int } type X { d: Int }";
    assert_eq!(shape(&graphql_metadata("x", sdl).unwrap()), ["X: d"]);
    // with a schema block, a type merely named Query is an ordinary type
    let sdl = "schema { query: Root } type Root { a: Int } type Query { q: Int }";
    assert_eq!(shape(&graphql_metadata("x", sdl).unwrap()), ["Query: q"]);
}

#[test]
fn graphql_refuses_broken_input() {
    for bad in [
        "type A { a: Int",
        "type A { a: Int }}",
        r#"type A { "unterminated a: Int }"#,
        r#"""" never closed type A { a: Int }"#,
        "type A { a(x: Int: Int }",
        "type { a: Int }",
    ] {
        assert!(graphql_metadata("x", bad).is_err(), "{bad:?}");
    }
    let deep = format!(
        "type A {{ a: {}Int{} }}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert!(
        graphql_metadata("x", &deep).is_err(),
        "list nesting past the depth limit"
    );
    let deep_args = format!(
        "type A {{ a(x: {}1{}): Int }}",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert!(graphql_metadata("x", &deep_args).is_err());
    let big = format!(
        "# {}\ntype A {{ a: Int }}",
        "x".repeat(SCHEMA_FILE_MAX_BYTES)
    );
    assert!(graphql_metadata("x", &big).unwrap_err().contains("bytes"));
}

const RUST: &str = r#"
/// A credential.
pub struct Credentials {
    pub access_key_id: String,
    secret: Option<String>,
    pub expiration: Option<Vec<u8>>,
}
pub struct CredentialsBuilder { x: u8 }
pub struct Unit;
pub struct Tuple(pub u8);
pub enum Kind { A, B }
struct Private { a: u8 }
pub mod types {
    pub struct Inner { pub v: std::collections::HashMap<String, Vec<u8>> }
    mod hidden { pub struct Deep { pub w: u8 } }
}
impl Credentials { pub fn f(&self) -> bool { 1 < 2 && "}}}}" != "{" } }
"#;

#[test]
fn rust_entities_are_pub_structs_with_named_fields() {
    let m = rust_metadata("sts", RUST).unwrap();
    assert_eq!(m.connector_type, "rust");
    assert_eq!(
        shape(&m),
        [
            "Credentials: access_key_id, expiration, secret",
            "Deep: w",
            "Inner: v"
        ],
        "builders, unit and tuple structs, enums and private structs are not entities; \
         private fields are properties"
    );
    assert!(field(&m, "Credentials", "secret").nullable, "Option");
    assert!(!field(&m, "Credentials", "access_key_id").nullable);
    assert_eq!(
        field(&m, "Credentials", "access_key_id").data_type,
        "String"
    );
    assert_eq!(
        field(&m, "Inner", "v").data_type,
        "std::collections::HashMap<String, Vec<u8>>"
    );
}

#[test]
fn rust_refuses_broken_or_too_deep_input() {
    assert!(rust_metadata("x", "pub struct A { a: u8").is_err());
    // nesting deep enough to overflow a recursive parser's stack is refused before parsing
    let n = SCHEMA_FILE_MAX_DEPTH * 400;
    for deep in [
        format!(
            "pub struct A {{ a: {}u8{} }}",
            "Vec<".repeat(n),
            ">".repeat(n)
        ),
        format!("pub struct A {{ a: {}u8{} }}", "(".repeat(n), ")".repeat(n)),
        format!("fn f() {{ {}1{} }}", "(".repeat(n), ")".repeat(n)),
    ] {
        let e = rust_metadata("x", &deep).unwrap_err();
        assert!(e.contains("nest"), "{e}");
    }
    // brackets inside strings and comments neither hide nor add depth
    let hidden = format!(
        "fn f() {{ g(\"{}\", {}1{}) }}",
        ")".repeat(n),
        "(".repeat(n),
        ")".repeat(n)
    );
    assert!(rust_metadata("x", &hidden).unwrap_err().contains("nest"));
    let quoted = format!(
        "/* {} */ pub struct A {{ a: &'static str, b: char }} const S: &str = r#\"\"{}\"#; const C: char = '(';",
        "(".repeat(n),
        "[".repeat(n)
    );
    assert_eq!(shape(&rust_metadata("x", &quoted).unwrap()), ["A: a, b"]);
    let big = format!(
        "// {}\npub struct A {{ a: u8 }}",
        "x".repeat(SCHEMA_FILE_MAX_BYTES)
    );
    assert!(rust_metadata("x", &big).unwrap_err().contains("bytes"));
}

#[test]
fn rust_caps_fields_per_entity() {
    let fields: Vec<String> = (0..SCHEMA_FILE_MAX_FIELDS + 1)
        .map(|i| format!("f{i:05}: u8"))
        .collect();
    let m = rust_metadata("x", &format!("pub struct W {{ {} }}", fields.join(", "))).unwrap();
    assert_eq!(m.containers[0].fields.len(), SCHEMA_FILE_MAX_FIELDS);
    assert!(m.containers[0].fields_truncated && m.truncated);
}

/// Seeded mutations of the fixtures: every reader returns, Ok or Err, and never panics.
#[test]
fn readers_survive_mutated_input() {
    let mut state: u64 = 0x5eed_2026_1206;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let pieces = [
        "{", "}", "[", "]", "(", ")", "\"", "\"\"\"", "#", "<", ">", "'", "r#\"", "/*", "*/", "\\",
        ":", ",", "!", "@", "&", "|", "=", "é", "\u{0}",
    ];
    for _ in 0..3000 {
        for (src, read) in [
            (
                OPENAPI,
                openapi_metadata as fn(&str, &str) -> Result<ConnectorMetadata, String>,
            ),
            (GRAPHQL, graphql_metadata),
            (RUST, rust_metadata),
        ] {
            let mut s: Vec<char> = src.chars().collect();
            for _ in 0..(1 + next() % 4) {
                let at = (next() as usize) % (s.len() + 1);
                match next() % 3 {
                    0 if at < s.len() => {
                        s.remove(at);
                    }
                    _ => {
                        let p = pieces[(next() as usize) % pieces.len()];
                        for (i, c) in p.chars().enumerate() {
                            s.insert(at + i, c);
                        }
                    }
                }
            }
            let s: String = s.into_iter().collect();
            read("fuzz", &s).ok();
        }
    }
}

#[test]
fn rust_where_clauses_and_raw_identifiers() {
    let src = r#"
pub struct H<F> where F: Fn(u8) -> u8 { pub f: F }
pub struct W<T> where [T; 4]: Copy, T: Default { pub t: T }
pub struct T2<T>(T) where T: Copy;
pub struct U<T> where T: Copy;
pub struct Raw { pub r#type: Option<u8>, r#match: u8 }
"#;
    let m = rust_metadata("x", src).unwrap();
    assert_eq!(
        shape(&m),
        ["H: f", "Raw: match, type", "W: t"],
        "a where clause holds brackets and semicolons; r# is escape syntax, not part of the name"
    );
    assert!(field(&m, "Raw", "type").nullable);
}

#[test]
fn openapi_ref_budget_marks_the_entity_and_pointer_escapes_resolve() {
    let mut parts: Vec<String> = (0..300)
        .map(|i| format!(r##"{{"$ref": "#/components/schemas/P{i}"}}"##))
        .collect();
    parts.push(r#"{"properties": {"own": {"type": "string"}}}"#.into());
    let mut schemas: Vec<String> = (0..300)
        .map(|i| format!(r#""P{i}": {{"properties": {{"p{i}": {{"type": "string"}}}}}}"#))
        .collect();
    schemas.push(format!(r#""Big": {{"allOf": [{}]}}"#, parts.join(",")));
    let doc = format!(
        r#"{{"components": {{"schemas": {{{}}}}}}}"#,
        schemas.join(",")
    );
    let m = openapi_metadata("x", &doc).unwrap();
    let big = m.containers.iter().find(|c| c.name == "Big").unwrap();
    assert!(
        big.fields_truncated,
        "properties past the reference budget are unknown, not absent"
    );
    assert!(m
        .containers
        .iter()
        .filter(|c| c.name != "Big")
        .all(|c| !c.fields_truncated));

    // JSON Pointer escapes in a $ref: ~1 is '/', ~0 is '~'
    let doc = r##"{"components": {"schemas": {
      "A/B": {"properties": {"ab": {"type": "string"}}},
      "C~D": {"properties": {"cd": {"type": "string"}}},
      "E": {"allOf": [{"$ref": "#/components/schemas/A~1B"}, {"$ref": "#/components/schemas/C~0D"}],
            "properties": {"link": {"$ref": "#/components/schemas/A~1B"}}}}}}"##;
    let m = openapi_metadata("x", doc).unwrap();
    assert_eq!(shape(&m), ["A/B: ab", "C~D: cd", "E: ab, cd, link"]);
    assert_eq!(field(&m, "E", "link").data_type, "A/B");
}

#[test]
fn graphql_legacy_implements_lists() {
    for sdl in [
        "type Film implements Node, Named { id: ID! } type Person { name: String }",
        "type Film implements Node Named { id: ID! } type Person { name: String }",
        "type Film implements Node, Named @key(fields: \"id\") { id: ID! } type Person { name: String }",
    ] {
        let m = graphql_metadata("x", sdl).unwrap_or_else(|e| panic!("{sdl}: {e}"));
        assert_eq!(shape(&m), ["Film: id", "Person: name"], "{sdl}");
    }
}

#[test]
fn openapi_unions_name_their_members_and_nothing_vanishes() {
    let doc = r##"{"openapi": "3.1.0", "components": {"schemas": {
        "Owner": {"type": "object", "properties": {"name": {"type": "string"}}},
        "Pet": {"type": "object", "properties": {
            "either": {"oneOf": [{"type": "string"}, {"$ref": "#/components/schemas/Owner"}]},
            "any": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
            "listed": {"type": ["string", "null"]},
            "far": {"$ref": "https://example.test/schemas/Remote.json"}
        }}}}}"##;
    let m = openapi_metadata("u", doc).unwrap();
    // a union reads like a listed type: each member, in order; an external reference is named, never fetched
    assert_eq!(field(&m, "Pet", "either").data_type, "string|Owner");
    assert_eq!(field(&m, "Pet", "any").data_type, "integer|null");
    assert_eq!(field(&m, "Pet", "listed").data_type, "string|null");
    assert_eq!(
        field(&m, "Pet", "far").data_type,
        "https://example.test/schemas/Remote.json"
    );
}

#[test]
fn openapi_a_required_field_that_may_be_null_is_nullable() {
    let doc = r##"{"openapi": "3.1.0", "components": {"schemas": {
        "Pet": {"type": "object", "required": ["a", "b", "c", "d", "e"], "properties": {
            "a": {"type": "string", "nullable": true},
            "b": {"type": ["string", "null"]},
            "c": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
            "d": {"type": "string"},
            "e": {"oneOf": [{"type": ["string", "null"]}]}
        }}}}}"##;
    let m = openapi_metadata("n", doc).unwrap();
    for f in ["a", "b", "c", "e"] {
        assert!(
            field(&m, "Pet", f).nullable,
            "{f}: required, but it may be null"
        );
    }
    assert!(!field(&m, "Pet", "d").nullable);
}
