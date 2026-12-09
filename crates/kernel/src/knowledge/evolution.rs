//! How one ontology version differs from the one before it, and what that means for its readers.
//!
//! [`classify`] compares two definitions element by element and grades each change as patch (a
//! documentation or metadata correction), minor (something added) or major (something removed or
//! changed in meaning). The grade is computed, never taken from a caller, and it fails closed: a
//! change this server cannot judge, such as one to a key it does not know, is major.
//!
//! A change names its section, its element and the fields that changed, never a stored value, so a
//! report can be shown to any reader of the ontology.

use super::diagnostics::Diagnostic;
use super::ontology::OntologyDef;
use std::fmt;

/// How much a change matters to a reader of the previous version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    None,
    Patch,
    Minor,
    Major,
}

/// What happened to an element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

/// One changed element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub section: &'static str,
    pub element: String,
    pub kind: ChangeKind,
    pub level: Level,
    /// The fields of a changed element whose content differs.
    pub fields: Vec<String>,
}

/// Every change between two versions, in a fixed order, and the largest level among them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evolution {
    pub changes: Vec<Change>,
    pub level: Option<Level>,
}

/// Compare two versions of one ontology.
pub fn classify(_old: &OntologyDef, _new: &OntologyDef) -> Evolution {
    Evolution::default()
}

impl Evolution {
    /// The compatibility diagnostics of this change.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        vec![]
    }
}

/// A `MAJOR.MINOR.PATCH` version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemanticVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemanticVersion {
    /// The version of a first publication.
    pub const FIRST: SemanticVersion = SemanticVersion {
        major: 1,
        minor: 0,
        patch: 0,
    };

    pub fn parse(_s: &str) -> Option<SemanticVersion> {
        None
    }

    /// The version after a change of `level`; `None` if a part would overflow.
    pub fn next(self, _level: Level) -> Option<SemanticVersion> {
        None
    }
}

impl fmt::Display for SemanticVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}
