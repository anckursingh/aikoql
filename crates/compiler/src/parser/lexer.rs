//! Aikoql Lexer — tokenizer per MRFC-0010 §3 (Lexer).
//!
//! Hand-written, zero-allocation where possible. Produces a `Token` stream
//! with source spans for diagnostics.

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    // Keywords
    Match,
    Where,
    And,
    Or,
    Return,
    Similar,
    To,
    Score,
    Bm25,
    Using,
    Embedding,
    Traverse,
    Create,
    Update,
    Delete,
    Ingest,
    Extract,
    Tables,
    Entities,
    Build,
    Relationships,
    Commit,
    Explain,
    // v0.3 K2: temporal + epistemic query operators
    AsOf,
    // T-58 (P3-008 LOW): AS_OF JOURNAL <n> — the journal-seq clock domain
    Journal,
    Between,
    Historical,
    // G-001 (POC-3): CHANGESET BETWEEN <a> AND <b> — generations minted in
    // the half-open (a, b] commit window
    Changeset,
    Epistemic,
    // QL-006: provenance filter (SOURCE "artifact")
    Source,
    // EXE-006: pagination (LIMIT n [OFFSET m])
    Limit,
    Offset,
    // P3-M4 §62: TRAVERSE <rel> [DEPTH n]
    Depth,
    // P5-M2 (ND-02): ORDER BY / GROUP BY / JOIN ... ON
    Order,
    By,
    Group,
    // P5-M6 (ND-06): LEFT JOIN — the optional kind prefix.
    Left,
    Join,
    On,
    Asc,
    Desc,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    // Symbols
    Eq,     // ==
    Neq,    // !=
    Lt,     // <
    Gt,     // >
    Lte,    // <=
    Gte,    // >=
    LParen, // (
    RParen, // )
    Comma,  // ,
    Dot,    // .
    Star,   // *
    // Literals
    Ident(String),
    StringLit(String),
    Number(f64),
    // Special
    Eof,
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Span {
    pub line: usize,
    pub col: usize,
}

pub struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
    /// Span of the most recently returned token.
    pub last_span: Span,
    /// The source spelling when the most recent token was a word (identifier
    /// or keyword), else `None`: lets the parser read a keyword as a name
    /// (a table `orders` becomes the class `Order`) with its case intact.
    pub last_word: Option<String>,
}

impl Lexer {
    pub fn new(source: &str) -> Self {
        Lexer {
            chars: source.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
            last_span: Span { line: 1, col: 1 },
            last_word: None,
        }
    }

    fn span(&self) -> Span {
        Span {
            line: self.line,
            col: self.col,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        if let Some(ch) = c {
            self.pos += 1;
            if ch == '\n' {
                self.line += 1;
                self.col = 1;
            } else {
                self.col += 1;
            }
        }
        c
    }

    fn skip_whitespace(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.advance();
            } else if c == '/' && self.chars.get(self.pos + 1) == Some(&'/') {
                // Line comment: skip to end of line.
                while let Some(ch) = self.advance() {
                    if ch == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    /// The rest of the word, read over letters, digits, '_' and '-', ends at a ':'.
    fn colon_ahead(&self) -> bool {
        self.chars[self.pos..]
            .iter()
            .find(|c| !(c.is_alphanumeric() || **c == '_' || **c == '-'))
            == Some(&':')
    }

    fn read_word(&mut self, first: char) -> Token {
        let mut s = String::new();
        s.push(first);
        // looked up once per word, at its first '-', so a long hyphenated word is read in one pass
        let mut colon_ends_word = None;
        while let Some(c) = self.peek() {
            // ':' joins ident segments — namespaced types like aikoql:document
            // (P3-M4 follow-up). It appears nowhere else in the grammar.
            // '-' joins segments of a NAMESPACED name only (aikoql:source-table, the schema KO
            // types, crm-prod:customers): in plain words it stays an operator error.
            let hyphen_in_namespace = c == '-'
                && self
                    .chars
                    .get(self.pos + 1)
                    .is_some_and(|n| n.is_alphanumeric() || *n == '_')
                && (s.contains(':') || *colon_ends_word.get_or_insert_with(|| self.colon_ahead()));
            if c.is_alphanumeric() || c == '_' || c == ':' || hyphen_in_namespace {
                s.push(c);
                self.advance();
            } else {
                break;
            }
        }
        self.last_word = Some(s.clone());
        match s.to_uppercase().as_str() {
            "MATCH" => Token::Match,
            "WHERE" => Token::Where,
            "AND" => Token::And,
            "OR" => Token::Or,
            "RETURN" => Token::Return,
            "SIMILAR" => Token::Similar,
            "TO" => Token::To,
            "SCORE" => Token::Score,
            "BM25" => Token::Bm25,
            "USING" => Token::Using,
            "EMBEDDING" => Token::Embedding,
            "TRAVERSE" => Token::Traverse,
            "DEPTH" => Token::Depth,
            "ORDER" => Token::Order,
            "BY" => Token::By,
            "GROUP" => Token::Group,
            "LEFT" => Token::Left,
            "JOIN" => Token::Join,
            "ON" => Token::On,
            "ASC" => Token::Asc,
            "DESC" => Token::Desc,
            "COUNT" => Token::Count,
            "SUM" => Token::Sum,
            "AVG" => Token::Avg,
            "MIN" => Token::Min,
            "MAX" => Token::Max,
            "CREATE" => Token::Create,
            "UPDATE" => Token::Update,
            "DELETE" => Token::Delete,
            "INGEST" => Token::Ingest,
            "EXTRACT" => Token::Extract,
            "TABLES" => Token::Tables,
            "ENTITIES" => Token::Entities,
            "BUILD" => Token::Build,
            "RELATIONSHIPS" => Token::Relationships,
            "COMMIT" => Token::Commit,
            "EXPLAIN" => Token::Explain,
            "AS_OF" => Token::AsOf,
            "JOURNAL" => Token::Journal,
            "BETWEEN" => Token::Between,
            "HISTORICAL" => Token::Historical,
            "CHANGESET" => Token::Changeset,
            "EPISTEMIC" => Token::Epistemic,
            "SOURCE" => Token::Source,
            "LIMIT" => Token::Limit,
            "OFFSET" => Token::Offset,
            _ => Token::Ident(s),
        }
    }

    fn read_string(&mut self) -> Token {
        let mut s = String::new();
        while let Some(c) = self.advance() {
            if c == '"' {
                return Token::StringLit(s);
            }
            s.push(c);
        }
        Token::Error("unterminated string".into())
    }

    fn read_number(&mut self, first: char) -> Token {
        let mut s = String::new();
        s.push(first);
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == '.' {
                s.push(c);
                self.advance();
            } else {
                break;
            }
        }
        match s.parse::<f64>() {
            Ok(n) => Token::Number(n),
            Err(_) => Token::Error(format!("invalid number: {}", s)),
        }
    }

    pub fn next_token(&mut self) -> Token {
        self.skip_whitespace();
        self.last_span = self.span();
        self.last_word = None;
        match self.advance() {
            None => Token::Eof,
            Some(c) if c.is_alphabetic() || c == '_' => self.read_word(c),
            Some(c) if c.is_ascii_digit() => self.read_number(c),
            Some('"') => self.read_string(),
            Some('=') => {
                if self.peek() == Some('=') {
                    self.advance();
                    Token::Eq
                } else {
                    Token::Error("expected '=='".into())
                }
            }
            Some('!') => {
                if self.peek() == Some('=') {
                    self.advance();
                    Token::Neq
                } else {
                    Token::Error("expected '!='".into())
                }
            }
            Some('<') => {
                if self.peek() == Some('=') {
                    self.advance();
                    Token::Lte
                } else {
                    Token::Lt
                }
            }
            Some('>') => {
                if self.peek() == Some('=') {
                    self.advance();
                    Token::Gte
                } else {
                    Token::Gt
                }
            }
            Some('(') => Token::LParen,
            Some(')') => Token::RParen,
            Some(',') => Token::Comma,
            Some('.') => Token::Dot,
            Some('*') => Token::Star,
            Some(other) => Token::Error(format!("unexpected character '{}'", other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(source: &str) -> Vec<Token> {
        let mut lex = Lexer::new(source);
        let mut out = Vec::new();
        loop {
            let t = lex.next_token();
            let done = matches!(t, Token::Eof | Token::Error(_));
            out.push(t);
            if done {
                break;
            }
        }
        out
    }

    #[test]
    fn lex_match_where_return() {
        let ts = tokens("MATCH Person WHERE company == \"Visa\" RETURN *");
        assert_eq!(ts[0], Token::Match);
        assert_eq!(ts[1], Token::Ident("Person".into()));
        assert_eq!(ts[2], Token::Where);
        assert_eq!(ts[3], Token::Ident("company".into()));
        assert_eq!(ts[4], Token::Eq);
        assert_eq!(ts[5], Token::StringLit("Visa".into()));
        assert_eq!(ts[6], Token::Return);
        assert_eq!(ts[7], Token::Star);
    }

    #[test]
    fn lex_namespaced_type_ident() {
        let ts = tokens("MATCH aikoql:document RETURN *");
        assert_eq!(ts[0], Token::Match);
        assert_eq!(ts[1], Token::Ident("aikoql:document".into()));
        assert_eq!(ts[2], Token::Return);
        assert_eq!(ts[3], Token::Star);
    }

    #[test]
    fn a_hyphen_joins_a_namespaced_type_name_only() {
        let ts = tokens("MATCH aikoql:source-table RETURN *");
        assert_eq!(ts[1], Token::Ident("aikoql:source-table".into()));
        assert_eq!(ts[2], Token::Return);
        let ts = tokens("MATCH ns:a-b-c WHERE x == 1 RETURN *");
        assert_eq!(ts[1], Token::Ident("ns:a-b-c".into()));
        // outside a namespaced name a hyphen is still not part of a word
        let ts = tokens("MATCH a-b RETURN *");
        assert_eq!(ts[1], Token::Ident("a".into()));
        assert!(matches!(ts[2], Token::Error(_)), "{ts:?}");
        // a trailing or doubled hyphen after a namespace is not swallowed into the name
        let ts = tokens("MATCH ns:a- RETURN *");
        assert_eq!(ts[1], Token::Ident("ns:a".into()), "{ts:?}");
    }

    #[test]
    fn a_hyphen_before_the_namespace_joins_the_name_too() {
        // a source may be named crm-prod; its imported types are crm-prod:<table>
        let ts = tokens("MATCH crm-prod:customers RETURN *");
        assert_eq!(ts[1], Token::Ident("crm-prod:customers".into()), "{ts:?}");
        let ts = tokens("MATCH a-b-c:t-1 RETURN *");
        assert_eq!(ts[1], Token::Ident("a-b-c:t-1".into()), "{ts:?}");
        // no ':' ahead in the word: still an operator error
        let ts = tokens("MATCH a-b RETURN x:y");
        assert_eq!(ts[1], Token::Ident("a".into()), "{ts:?}");
        let ts = tokens("MATCH a-:t RETURN *");
        assert_eq!(ts[1], Token::Ident("a".into()), "{ts:?}");
        // a long hyphenated name lexes whole (the ':' is looked for once, not per hyphen)
        let long = format!("{}a:t", "a-".repeat(200_000));
        let ts = tokens(&format!("MATCH {long} RETURN *"));
        assert_eq!(ts[1], Token::Ident(long), "a long name");
    }

    #[test]
    fn lex_similar_traverse() {
        let ts = tokens("MATCH Person SIMILAR TO \"John\" TRAVERSE managed_by RETURN explain");
        assert_eq!(ts[0], Token::Match);
        assert_eq!(ts[1], Token::Ident("Person".into()));
        assert_eq!(ts[2], Token::Similar);
        assert_eq!(ts[3], Token::To);
        assert_eq!(ts[4], Token::StringLit("John".into()));
        assert_eq!(ts[5], Token::Traverse);
        assert_eq!(ts[6], Token::Ident("managed_by".into()));
        assert_eq!(ts[7], Token::Return);
        assert_eq!(ts[8], Token::Explain);
    }

    #[test]
    fn lex_line_comment() {
        let ts = tokens("// comment\nMATCH Person RETURN *");
        assert_eq!(ts[0], Token::Match);
        assert_eq!(ts[1], Token::Ident("Person".into()));
    }

    #[test]
    fn lex_similar_with_score_bm25() {
        let ts = tokens("MATCH Person SIMILAR TO \"John\" SCORE BM25 RETURN *");
        assert_eq!(ts[0], Token::Match);
        assert_eq!(ts[4], Token::StringLit("John".into()));
        assert_eq!(ts[5], Token::Score);
        assert_eq!(ts[6], Token::Bm25);
    }

    #[test]
    fn lex_similar_with_using_embedding() {
        let ts = tokens("MATCH Doc SIMILAR TO \"concept\" USING EMBEDDING RETURN *");
        assert_eq!(ts[5], Token::Using);
        assert_eq!(ts[6], Token::Embedding);
    }

    #[test]
    fn lex_similar_with_both() {
        let ts = tokens("MATCH X SIMILAR TO \"q\" SCORE BM25 USING EMBEDDING RETURN koid");
        assert_eq!(ts[5], Token::Score);
        assert_eq!(ts[6], Token::Bm25);
        assert_eq!(ts[7], Token::Using);
        assert_eq!(ts[8], Token::Embedding);
    }
}
