//! One query path for every surface (REST, MCP, its stream): compile against the caller's
//! ontology, run each source's plan, and answer in canonical names unless raw output is asked
//! for.

/// How rows from an ontology class are answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Class property names, with the class and source of each row.
    #[default]
    Semantic,
    /// Each source's own column names, as stored.
    Raw,
}

impl Mode {
    /// The mode a request names (absent: semantic).
    pub(crate) fn parse(text: Option<&str>) -> Result<Mode, String> {
        match text {
            None | Some("") | Some("semantic") => Ok(Mode::Semantic),
            Some("raw") => Ok(Mode::Raw),
            Some(other) => Err(format!(
                "mode must be \"semantic\" or \"raw\", not {other:?}"
            )),
        }
    }
}
