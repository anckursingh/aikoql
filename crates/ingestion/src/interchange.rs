//! Bounded preflight and loss contract shared by ontology interchange adapters.
//! The caller must pass a document through this boundary before constructing
//! proposals or exporting a converted ontology.

use aikoql_kernel::knowledge::kom::{PropertyMap, Value as KernelValue};
use aikoql_kernel::OntologyDef;
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use serde_saphyr::{Budget, MergeKeyPolicy, Options};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ops::{Deref, DerefMut};

pub mod catalog;
pub mod dbt;
pub mod graph;
pub mod odcs;
pub mod ossie;
pub mod ossie_import;
pub mod turtle_import;

pub const MAX_DOCUMENT_BYTES: usize = 1_048_576;
/// JSON request envelopes may escape each document byte up to sixfold.
pub const MAX_REQUEST_BYTES: usize = 8 * MAX_DOCUMENT_BYTES;
pub const MAX_CONSTRUCTS: usize = 10_000;
pub const MAX_DEPTH: usize = 32;
pub const MAX_OUTPUT_BYTES: usize = 4_194_304;
pub const MAX_STORED_ONTOLOGY_BYTES: usize = 4_194_304;

/// Import previews must be publishable through the registry's physical lookup
/// key. A second class for the same source/container would change that lookup.
pub(crate) fn check_import_mapping_keys(definition: &OntologyDef) -> Result<(), Error> {
    let mut keys = BTreeSet::new();
    for mapping in &definition.mappings {
        if !keys.insert((&mapping.source, &mapping.physical_type)) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_MAPPING_COLLISION",
                "datasets resolve to the same source and physical type",
            ));
        }
    }
    Ok(())
}

/// A tagged, byte-exact JSON representation of every kernel `Value`. In
/// particular, floating values use their IEEE-754 bits: serde_json's normal
/// number serializer writes NaN and infinity as null, losing unknown fields.
pub struct LosslessPropertyMap<'a>(pub &'a PropertyMap);

struct LosslessValue<'a>(&'a KernelValue);
struct LosslessList<'a>(&'a [KernelValue]);

impl Serialize for LosslessPropertyMap<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            map.serialize_entry(key, &LosslessValue(value))?;
        }
        map.end()
    }
}

impl Serialize for LosslessList<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut list = serializer.serialize_seq(Some(self.0.len()))?;
        for value in self.0 {
            list.serialize_element(&LosslessValue(value))?;
        }
        list.end()
    }
}

impl Serialize for LosslessValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if matches!(self.0, KernelValue::Null) {
            return serializer.serialize_str("Null");
        }
        let mut map = serializer.serialize_map(Some(1))?;
        match self.0 {
            KernelValue::Null => unreachable!(),
            KernelValue::Bool(v) => map.serialize_entry("Bool", v)?,
            KernelValue::Int(v) => map.serialize_entry("Int", v)?,
            KernelValue::Float(v) => {
                map.serialize_entry("FloatBits", &format!("{:016x}", v.to_bits()))?
            }
            KernelValue::Text(v) => map.serialize_entry("Text", v)?,
            KernelValue::Bytes(v) => map.serialize_entry("Bytes", v)?,
            KernelValue::List(v) => map.serialize_entry("List", &LosslessList(v))?,
            KernelValue::Map(v) => map.serialize_entry("Map", &LosslessPropertyMap(v))?,
        }
        map.end()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Ossie03,
    Dbt112,
    Odcs31,
    Odcs30,
    DataHub,
    OpenMetadata,
    JsonLd,
    RdfTurtle,
}

impl Format {
    pub fn from_wire(s: &str) -> Option<Self> {
        match s {
            "ossie_0_3" => Some(Self::Ossie03),
            "dbt_1_12" => Some(Self::Dbt112),
            "odcs_3_1" => Some(Self::Odcs31),
            "odcs_3_0" => Some(Self::Odcs30),
            "datahub" => Some(Self::DataHub),
            "openmetadata" => Some(Self::OpenMetadata),
            "jsonld" => Some(Self::JsonLd),
            "rdf_turtle" => Some(Self::RdfTurtle),
            _ => None,
        }
    }

    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Ossie03 => "ossie_0_3",
            Self::Dbt112 => "dbt_1_12",
            Self::Odcs31 => "odcs_3_1",
            Self::Odcs30 => "odcs_3_0",
            Self::DataHub => "datahub",
            Self::OpenMetadata => "openmetadata",
            Self::JsonLd => "jsonld",
            Self::RdfTurtle => "rdf_turtle",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Mapped,
    Approximated,
    Dropped,
    Unsupported,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LossEntry {
    pub path: String,
    pub construct: String,
    pub disposition: Disposition,
    pub portable: bool,
    pub reason_code: String,
    pub explanation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LossReport {
    pub format: String,
    pub format_version: String,
    pub source_digest: String,
    pub losses: Vec<LossEntry>,
}

impl LossReport {
    pub fn sort(&mut self) {
        self.losses.sort_by(|a, b| {
            (&a.path, &a.construct, &a.reason_code).cmp(&(&b.path, &b.construct, &b.reason_code))
        });
    }

    /// Valid documents either have an accepted complete inventory, or the
    /// caller receives this same inventory with a loss refusal. An unknown
    /// construct cannot be silently ignored.
    pub fn check(&self, allow_approximation: bool, allow_drop: bool) -> Result<(), Error> {
        for entry in &self.losses {
            let refused = match entry.disposition {
                Disposition::Mapped => false,
                Disposition::Approximated => !allow_approximation,
                Disposition::Dropped => !allow_drop,
                Disposition::Unsupported => true,
            };
            if refused {
                return Err(Error::loss_refused());
            }
        }
        Ok(())
    }
}

/// A report whose JSON bytes are charged before each entry is retained.
/// Import adapters use this while walking caller-controlled nested values.
#[derive(Clone)]
pub(crate) struct BoundedReport {
    inner: LossReport,
    bytes: usize,
    overflow: bool,
}

impl BoundedReport {
    pub(crate) fn new(inner: LossReport) -> Self {
        let bytes = serde_json::to_vec(&inner).map_or(MAX_OUTPUT_BYTES, |encoded| encoded.len());
        Self {
            inner,
            bytes,
            overflow: false,
        }
    }

    pub(crate) fn push(&mut self, entry: LossEntry) {
        if self.overflow {
            return;
        }
        struct Counter(usize, usize);
        impl std::io::Write for Counter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if data.len() > self.1.saturating_sub(self.0) {
                    return Err(std::io::Error::other("loss report byte limit"));
                }
                self.0 += data.len();
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counter = Counter(0, MAX_OUTPUT_BYTES.saturating_sub(self.bytes + 1));
        if serde_json::to_writer(&mut counter, &entry).is_err() {
            self.overflow = true;
            return;
        }
        self.bytes += counter.0 + 1;
        self.inner.losses.push(entry);
    }

    pub(crate) fn overflow(&self) -> bool {
        self.overflow
    }
    pub(crate) fn report(&self) -> &LossReport {
        &self.inner
    }
}

impl Deref for BoundedReport {
    type Target = LossReport;
    fn deref(&self) -> &LossReport {
        &self.inner
    }
}
impl DerefMut for BoundedReport {
    fn deref_mut(&mut self) -> &mut LossReport {
        &mut self.inner
    }
}
impl From<BoundedReport> for LossReport {
    fn from(report: BoundedReport) -> Self {
        report.inner
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    Invalid,
    TooLarge,
    UnsupportedVersion,
    UnsupportedFormat,
    LossRefused,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
    pub kind: ErrorKind,
    pub code: &'static str,
    pub message: &'static str,
}

impl Error {
    fn new(kind: ErrorKind, code: &'static str, message: &'static str) -> Self {
        Self {
            kind,
            code,
            message,
        }
    }

    pub(crate) fn loss_refused() -> Self {
        Self::new(
            ErrorKind::LossRefused,
            "INTERCHANGE_LOSS_REFUSED",
            "conversion requires an explicit loss option",
        )
    }

    pub fn status(&self) -> u16 {
        match self.kind {
            ErrorKind::Invalid => 400,
            ErrorKind::TooLarge => 413,
            ErrorKind::UnsupportedVersion | ErrorKind::UnsupportedFormat => 415,
            ErrorKind::LossRefused => 422,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

/// A checked document; callers cannot forge the digest or skip parser budgets.
///
/// ```compile_fail
/// use aikoql_ingestion::interchange::{Format, Preflight};
/// let _ = Preflight {
///     format: Format::Dbt112, version: "1.12".into(),
///     digest: "forged".into(), document: serde_json::Value::Null,
/// };
/// ```
pub struct Preflight {
    format: Format,
    version: String,
    digest: String,
    document: Value,
}

impl Preflight {
    pub fn format(&self) -> Format {
        self.format
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn document(&self) -> &Value {
        &self.document
    }
}

/// Serialize without allowing an output document or report to exceed the
/// conversion budget. The writer refuses the byte that would cross the cap.
pub fn bounded_json<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    struct Writer {
        bytes: Vec<u8>,
        hit_limit: bool,
    }
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > MAX_OUTPUT_BYTES.saturating_sub(self.bytes.len()) {
                self.hit_limit = true;
                return Err(std::io::Error::other("interchange output limit"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Writer {
        bytes: Vec::new(),
        hit_limit: false,
    };
    if serde_json::to_writer(&mut out, value).is_err() {
        return Err(if out.hit_limit {
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_OUTPUT_TOO_LARGE",
                "conversion output exceeds byte limit",
            )
        } else {
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_SERIALIZATION_INVALID",
                "conversion output cannot be serialized",
            )
        });
    }
    Ok(out.bytes)
}

/// Hash the existing stored property map without materializing another copy.
/// This is the export-side input budget, checked before ontology decoding.
pub fn bounded_source_digest<T: Serialize>(value: &T) -> Result<String, Error> {
    struct Hasher {
        digest: Sha256,
        bytes: usize,
        hit_limit: bool,
    }
    impl std::io::Write for Hasher {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if data.len() > MAX_STORED_ONTOLOGY_BYTES.saturating_sub(self.bytes) {
                self.hit_limit = true;
                return Err(std::io::Error::other("interchange source limit"));
            }
            self.digest.update(data);
            self.bytes += data.len();
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hasher = Hasher {
        digest: Sha256::new(),
        bytes: 0,
        hit_limit: false,
    };
    if serde_json::to_writer(&mut hasher, value).is_err() {
        return Err(if hasher.hit_limit {
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_ONTOLOGY_TOO_LARGE",
                "stored ontology exceeds export input limit",
            )
        } else {
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_ONTOLOGY_INVALID",
                "stored ontology cannot be serialized",
            )
        });
    }
    Ok(format!("sha256:{:x}", hasher.digest.finalize()))
}

/// Bound the stored tree before recursive serialization or ontology decoding.
/// Each map entry or list item is one construct, including unknown extensions.
pub fn check_stored_ontology_budget(props: &PropertyMap) -> Result<(), Error> {
    let too_complex = || {
        Error::new(
            ErrorKind::TooLarge,
            "INTERCHANGE_ONTOLOGY_TOO_COMPLEX",
            "stored ontology exceeds structural limits",
        )
    };
    let mut count = props.len();
    if count > MAX_CONSTRUCTS {
        return Err(too_complex());
    }
    let mut stack: Vec<_> = props.values().map(|value| (value, 1_usize)).collect();
    while let Some((value, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(too_complex());
        }
        match value {
            KernelValue::List(items) => {
                count = count.checked_add(items.len()).ok_or_else(too_complex)?;
                if count > MAX_CONSTRUCTS {
                    return Err(too_complex());
                }
                stack.extend(items.iter().map(|child| (child, depth + 1)));
            }
            KernelValue::Map(items) => {
                count = count.checked_add(items.len()).ok_or_else(too_complex)?;
                if count > MAX_CONSTRUCTS {
                    return Err(too_complex());
                }
                stack.extend(items.values().map(|child| (child, depth + 1)));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parse one JSON/YAML interchange document with strict resource budgets.
/// JSON is valid YAML 1.2, so both forms share duplicate-key and depth checks.
pub fn preflight_import(format: Format, document: &str) -> Result<Preflight, Error> {
    if !matches!(
        format,
        Format::Ossie03
            | Format::Dbt112
            | Format::Odcs31
            | Format::Odcs30
            | Format::DataHub
            | Format::OpenMetadata
    ) {
        return Err(Error::new(
            ErrorKind::UnsupportedFormat,
            "INTERCHANGE_FORMAT_UNSUPPORTED",
            "format has no import adapter",
        ));
    }
    if document.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::new(
            ErrorKind::TooLarge,
            "INTERCHANGE_DOCUMENT_TOO_LARGE",
            "document exceeds input byte limit",
        ));
    }
    let mut budget = Budget::default();
    budget.max_depth = MAX_DEPTH;
    budget.max_nodes = MAX_CONSTRUCTS;
    budget.max_events = MAX_CONSTRUCTS * 4;
    budget.max_aliases = 0;
    budget.max_anchors = 0;
    budget.max_documents = 1;
    budget.max_total_scalar_bytes = MAX_DOCUMENT_BYTES;
    let mut options = Options::default();
    options.budget = Some(budget);
    options.merge_keys = MergeKeyPolicy::Error;
    options.reject_unsupported_tags = true;
    options.with_snippet = false;
    let parsed: Value = serde_saphyr::from_str_with_options(document, options).map_err(|e| {
        if matches!(e, serde_saphyr::Error::Budget { .. }) {
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_DOCUMENT_TOO_COMPLEX",
                "document exceeds structural limits",
            )
        } else {
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_DOCUMENT_INVALID",
                "document is malformed",
            )
        }
    })?;
    let root = parsed.as_object().ok_or_else(|| {
        Error::new(
            ErrorKind::Invalid,
            "INTERCHANGE_DOCUMENT_INVALID",
            "document root must be a mapping",
        )
    })?;
    let version = match format {
        Format::Ossie03 => {
            let version = root.get("version").and_then(Value::as_str).ok_or_else(|| {
                Error::new(
                    ErrorKind::Invalid,
                    "INTERCHANGE_DOCUMENT_INVALID",
                    "Ossie version is required",
                )
            })?;
            if version != "0.3.0.dev0" {
                return Err(Error::new(
                    ErrorKind::UnsupportedVersion,
                    "INTERCHANGE_VERSION_UNSUPPORTED",
                    "Ossie version is unsupported",
                ));
            }
            version
        }
        Format::Dbt112 => "1.12",
        Format::Odcs31 | Format::Odcs30 => {
            let api_version = root
                .get("apiVersion")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Invalid,
                        "INTERCHANGE_DOCUMENT_INVALID",
                        "ODCS apiVersion is required",
                    )
                })?;
            let Some((parsed_ver, _)) = odcs::parse_odcs_version(api_version) else {
                return Err(Error::new(
                    ErrorKind::UnsupportedVersion,
                    "INTERCHANGE_ODCS_VERSION_UNSUPPORTED",
                    "ODCS apiVersion is unsupported (supported: v3.1.x, v3.0.x, v2.2.x)",
                ));
            };
            if format == Format::Odcs30 && parsed_ver == odcs::OdcsVersion::V3_1 {
                return Err(Error::new(
                    ErrorKind::UnsupportedVersion,
                    "INTERCHANGE_ODCS_VERSION_UNSUPPORTED",
                    "odcs_3_0 format does not accept v3.1.x documents; use odcs_3_1",
                ));
            }
            api_version
        }
        Format::DataHub => "datahub-dataset-v1",
        Format::OpenMetadata => "openmetadata-table-v1",
        _ => unreachable!("importable formats checked above"),
    };
    let digest = format!("sha256:{:x}", Sha256::digest(document.as_bytes()));
    Ok(Preflight {
        format,
        version: version.to_owned(),
        digest,
        document: parsed,
    })
}

/// Parse a JSON API envelope with the same duplicate-key and structural
/// limits as an interchange document. serde_json's Value parser alone keeps
/// the last duplicate mapping key, which can silently switch a source binding.
pub fn parse_json_request(body: &str) -> Result<Value, Error> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err(Error::new(
            ErrorKind::TooLarge,
            "INTERCHANGE_REQUEST_TOO_LARGE",
            "interchange request exceeds byte limit",
        ));
    }
    let mut budget = Budget::default();
    budget.max_depth = MAX_DEPTH;
    budget.max_nodes = MAX_CONSTRUCTS;
    budget.max_events = MAX_CONSTRUCTS * 4;
    budget.max_aliases = 0;
    budget.max_anchors = 0;
    budget.max_documents = 1;
    budget.max_total_scalar_bytes = MAX_DOCUMENT_BYTES + 65_536;
    let mut options = Options::default();
    options.budget = Some(budget);
    options.merge_keys = MergeKeyPolicy::Error;
    options.reject_unsupported_tags = true;
    options.with_snippet = false;
    let _: Value = serde_saphyr::from_str_with_options(body, options).map_err(|error| {
        if matches!(error, serde_saphyr::Error::Budget { .. }) {
            Error::new(
                ErrorKind::TooLarge,
                "INTERCHANGE_REQUEST_TOO_COMPLEX",
                "interchange request exceeds structural limits",
            )
        } else {
            Error::new(
                ErrorKind::Invalid,
                "INTERCHANGE_ARGUMENT_INVALID",
                "request body must be unique-key JSON",
            )
        }
    })?;
    serde_json::from_str(body).map_err(|_| {
        Error::new(
            ErrorKind::Invalid,
            "INTERCHANGE_ARGUMENT_INVALID",
            "request body must be JSON",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_alias_tag_and_multidoc_are_refused() {
        for input in [
            "version: 0.3.0.dev0\nname: &x shop\ndatasets: [*x]",
            "version: 0.3.0.dev0\nname: !secret shop\ndatasets: []",
            "version: 0.3.0.dev0\nname: shop\ndatasets: []\n---\nname: other",
        ] {
            assert!(preflight_import(Format::Ossie03, input).is_err(), "{input}");
        }
    }

    #[test]
    fn duplicate_json_yaml_keys_refused() {
        for input in [
            "version: 0.3.0.dev0\nname: a\nname: b\ndatasets: []",
            r#"{"version":"0.3.0.dev0","name":"a","name":"b","datasets":[]}"#,
        ] {
            assert!(preflight_import(Format::Ossie03, input).is_err(), "{input}");
        }
    }

    #[test]
    fn loss_report_refuses_implicit_drop_and_approximation() {
        let report = LossReport {
            format: "ossie_0_3".into(),
            format_version: "0.3.0.dev0".into(),
            source_digest: "sha256:test".into(),
            losses: vec![
                LossEntry {
                    path: "/classes/A".into(),
                    construct: "class".into(),
                    disposition: Disposition::Dropped,
                    portable: false,
                    reason_code: "NO_MAPPING".into(),
                    explanation: "unmapped class".into(),
                },
                LossEntry {
                    path: "/metrics/m".into(),
                    construct: "metric".into(),
                    disposition: Disposition::Approximated,
                    portable: false,
                    reason_code: "NONPORTABLE".into(),
                    explanation: "extension".into(),
                },
            ],
        };
        assert_eq!(
            report.check(false, false).unwrap_err().kind,
            ErrorKind::LossRefused
        );
        assert_eq!(
            report.check(false, true).unwrap_err().kind,
            ErrorKind::LossRefused
        );
        assert!(report.check(true, true).is_ok());
    }

    #[test]
    fn document_limits_and_malformed_input_have_no_construct_report() {
        let huge = "x".repeat(MAX_DOCUMENT_BYTES + 1);
        let err = preflight_import(Format::Ossie03, &huge).err().unwrap();
        assert_eq!(err.kind, ErrorKind::TooLarge);
        assert_eq!(err.code, "INTERCHANGE_DOCUMENT_TOO_LARGE");
        let err = preflight_import(Format::Ossie03, "version: [broken")
            .err()
            .unwrap();
        assert_eq!(err.kind, ErrorKind::Invalid);
        assert_eq!(err.code, "INTERCHANGE_DOCUMENT_INVALID");
    }

    #[test]
    fn deep_nesting_and_too_many_nodes_are_refused() {
        let mut deep = "version: 0.3.0.dev0\nname: shop\ndatasets: ".to_string();
        deep.push_str(&"[".repeat(MAX_DEPTH + 1));
        deep.push('x');
        deep.push_str(&"]".repeat(MAX_DEPTH + 1));
        assert_eq!(
            preflight_import(Format::Ossie03, &deep).err().unwrap().kind,
            ErrorKind::TooLarge
        );
        let mut wide = "version: 0.3.0.dev0\nname: shop\ndatasets:\n".to_string();
        wide.push_str(&"  - x\n".repeat(MAX_CONSTRUCTS + 1));
        assert_eq!(
            preflight_import(Format::Ossie03, &wide).err().unwrap().kind,
            ErrorKind::TooLarge
        );
    }

    #[test]
    fn output_expansion_is_refused() {
        let large = "x".repeat(MAX_OUTPUT_BYTES + 1);
        let err = bounded_json(&large).unwrap_err();
        assert_eq!(err.code, "INTERCHANGE_OUTPUT_TOO_LARGE");
    }

    #[test]
    fn interchange_10mb_input_is_refused_before_parse() {
        let document = "not valid YAML\n".repeat(800_000);
        assert!(document.len() > 10_000_000);
        let error = preflight_import(Format::Dbt112, &document).err().unwrap();
        assert_eq!(error.code, "INTERCHANGE_DOCUMENT_TOO_LARGE");
    }

    #[test]
    fn future_version_is_unsupported() {
        let err = preflight_import(
            Format::Ossie03,
            "version: 9.0.0\nname: shop\ndatasets:\n  - name: orders\n    source: orders\n",
        )
        .err()
        .unwrap();
        assert_eq!(err.kind, ErrorKind::UnsupportedVersion);
        assert_eq!(err.status(), 415);
    }

    #[test]
    fn interchange_fuzz_never_panics() {
        let mut state = 0x5eed_cafe_1234_5678_u64;
        for _ in 0..1024 {
            let mut input = Vec::new();
            for _ in 0..(state as usize % 512) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                input.push((state >> 24) as u8);
            }
            let text = String::from_utf8_lossy(&input);
            let _ = preflight_import(Format::Ossie03, &text);
        }
    }
}
