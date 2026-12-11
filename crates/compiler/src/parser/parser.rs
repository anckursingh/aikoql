//! Aikoql Parser — recursive descent per MRFC-0010 §3.
//! Error codes and messages are defined in `diagnostics.rs`.

use super::ast::*;
use super::diagnostics::{self, Diagnostic};
use super::lexer::{Lexer, Token};
use aikoql_kernel::ir::JoinKind;

pub type ParseError = Diagnostic;

/// Human-readable token name for error messages.
fn token_name(t: &Token) -> String {
    match t {
        Token::Match => "MATCH".into(),
        Token::Left => "LEFT".into(),
        Token::Where => "WHERE".into(),
        Token::And => "AND".into(),
        Token::Or => "OR".into(),
        Token::Return => "RETURN".into(),
        Token::Similar => "SIMILAR".into(),
        Token::To => "TO".into(),
        Token::Score => "SCORE".into(),
        Token::Bm25 => "BM25".into(),
        Token::Using => "USING".into(),
        Token::Embedding => "EMBEDDING".into(),
        Token::Traverse => "TRAVERSE".into(),
        Token::Depth => "DEPTH".into(),
        Token::Order => "ORDER".into(),
        Token::By => "BY".into(),
        Token::Group => "GROUP".into(),
        Token::Join => "JOIN".into(),
        Token::On => "ON".into(),
        Token::Asc => "ASC".into(),
        Token::Desc => "DESC".into(),
        Token::Count => "COUNT".into(),
        Token::Sum => "SUM".into(),
        Token::Avg => "AVG".into(),
        Token::Min => "MIN".into(),
        Token::Max => "MAX".into(),
        Token::Create => "CREATE".into(),
        Token::Update => "UPDATE".into(),
        Token::Delete => "DELETE".into(),
        Token::Ingest => "INGEST".into(),
        Token::Extract => "EXTRACT".into(),
        Token::Tables => "TABLES".into(),
        Token::Entities => "ENTITIES".into(),
        Token::Build => "BUILD".into(),
        Token::Relationships => "RELATIONSHIPS".into(),
        Token::Commit => "COMMIT".into(),
        Token::Explain => "EXPLAIN".into(),
        Token::AsOf => "AS_OF".into(),
        Token::Journal => "JOURNAL".into(),
        Token::Between => "BETWEEN".into(),
        Token::Historical => "HISTORICAL".into(),
        Token::Changeset => "CHANGESET".into(),
        Token::Epistemic => "EPISTEMIC".into(),
        Token::Source => "SOURCE".into(),
        Token::Limit => "LIMIT".into(),
        Token::Offset => "OFFSET".into(),
        Token::Eq => "==".into(),
        Token::Neq => "!=".into(),
        Token::Lt => "<".into(),
        Token::Gt => ">".into(),
        Token::Lte => "<=".into(),
        Token::Gte => ">=".into(),
        Token::LParen => "(".into(),
        Token::RParen => ")".into(),
        Token::Comma => ",".into(),
        Token::Dot => ".".into(),
        Token::Star => "*".into(),
        Token::Ident(s) => format!("'{}'", s),
        Token::StringLit(s) => format!("\"{}\"", s),
        Token::Number(n) => n.to_string(),
        Token::Eof => "end of input".into(),
        Token::Error(e) => e.clone(),
    }
}

// Local helpers that wrap diagnostics constructors with token formatting.
fn unexpected(got: &Token, line: usize, col: usize) -> Diagnostic {
    diagnostics::unexpected_token(&token_name(got), line, col)
}
fn expected_err(desc: &str, got: &Token, line: usize, col: usize) -> Diagnostic {
    diagnostics::expected_token(desc, &token_name(got), line, col)
}
fn eof_err(line: usize, col: usize) -> Diagnostic {
    diagnostics::unexpected_eof(line, col)
}

// ---- Parser ----
pub struct Parser {
    lexer: Lexer,
    current: Token,
    /// Source spelling of `current` when it is a word (see `Lexer::last_word`).
    current_word: Option<String>,
    line: usize,
    col: usize,
}

impl Parser {
    pub fn new(source: &str) -> Self {
        let mut lexer = Lexer::new(source);
        let current = lexer.next_token();
        let current_word = lexer.last_word.take();
        let line = lexer.last_span.line;
        let col = lexer.last_span.col;
        Parser {
            lexer,
            current,
            current_word,
            line,
            col,
        }
    }
    fn advance(&mut self) {
        self.current = self.lexer.next_token();
        self.current_word = self.lexer.last_word.take();
        self.line = self.lexer.last_span.line;
        self.col = self.lexer.last_span.col;
    }

    fn expect(&mut self, expected: Token) -> Result<(), ParseError> {
        if std::mem::discriminant(&self.current) == std::mem::discriminant(&expected) {
            self.advance();
            Ok(())
        } else {
            Err(expected_err(
                &format!("{:?}", expected),
                &self.current,
                self.line,
                self.col,
            ))
        }
    }

    /// A name: an identifier, or any keyword read as one with its spelling
    /// kept — ontology classes come from table names, and `orders`/`groups`
    /// are common ones. Clause keywords are only consumed where a name is
    /// required, so `MATCH Order ORDER BY x` still parses.
    fn expect_ident(&mut self, desc: &str) -> Result<String, ParseError> {
        match self.current_word.clone() {
            Some(word) => {
                self.advance();
                Ok(word)
            }
            None => Err(expected_err(desc, &self.current, self.line, self.col)),
        }
    }
    fn expect_string(&mut self) -> Result<String, ParseError> {
        match &self.current {
            Token::StringLit(s) => {
                let v = s.clone();
                self.advance();
                Ok(v)
            }
            _ => Err(expected_err(
                "string literal",
                &self.current,
                self.line,
                self.col,
            )),
        }
    }

    pub fn parse_statement(&mut self) -> Result<Statement, ParseError> {
        let statement = match &self.current {
            Token::Match => self.parse_match().map(Statement::Match),
            Token::Create => self.parse_create().map(Statement::Create),
            Token::Update => self.parse_update().map(Statement::Update),
            Token::Delete => self.parse_delete().map(Statement::Delete),
            Token::Ingest => self.parse_ingest().map(Statement::Ingest),
            _ => Err(unexpected(&self.current, self.line, self.col)
                .with_hint("try MATCH, CREATE, UPDATE, DELETE, or INGEST")),
        }?;
        // Nothing may follow a statement. Silently ignoring a tail drops filters: a query written
        // `MATCH T RETURN * WHERE a == 1` used to return every row of T as if it were the answer.
        if matches!(&self.current, Token::Error(m) if m == "unexpected character ';'") {
            self.advance(); // one trailing semicolon is habit, not an error
        }
        if self.current != Token::Eof {
            let clause = matches!(
                self.current,
                Token::Where
                    | Token::Similar
                    | Token::Traverse
                    | Token::AsOf
                    | Token::Between
                    | Token::Historical
                    | Token::Changeset
                    | Token::Epistemic
                    | Token::Source
                    | Token::Limit
                    | Token::Order
                    | Token::Group
                    | Token::Join
            );
            // a write's tail is a malformed property list: say the form it accepts
            let hint = match &statement {
                Statement::Create(c) => format!(
                    "write CREATE {} <property> == <value>, <property> == <value> — separate \
                     properties with commas",
                    c.entity
                ),
                Statement::Update(u) => format!(
                    "write UPDATE {} \"<koid>\" <property> == <value>, ... — separate \
                     properties with commas",
                    u.entity
                ),
                _ if clause => {
                    "clauses must come before RETURN: MATCH <type> WHERE ... RETURN *".into()
                }
                _ => "nothing may follow the end of a statement".into(),
            };
            return Err(unexpected(&self.current, self.line, self.col).with_hint(hint));
        }
        Ok(statement)
    }

    fn parse_match(&mut self) -> Result<MatchStatement, ParseError> {
        self.expect(Token::Match)?;
        let entity = self.expect_ident("entity name")?;
        let mut preds = Vec::new();
        let mut sim = None;
        let mut trav = None;
        let mut temporal = None;
        let mut epistemic = None;
        let mut provenance = None;
        let mut limit = None;
        let mut offset = None;
        let mut order_by = None;
        let mut group_by = None;
        let mut join = None;
        loop {
            match &self.current {
                Token::Where => {
                    self.advance();
                    // T-71 (POC-4): WHERE introduces one boolean expression
                    // with SQL precedence (AND binds tighter than OR) — a
                    // disjunction must not flatten into ANDed predicates.
                    preds.push(self.parse_or_expr()?);
                }
                Token::And | Token::Or => {
                    self.advance();
                    preds.push(self.parse_predicate()?);
                }
                Token::Similar => {
                    self.advance();
                    self.expect(Token::To)?;
                    let query = self.expect_string()?;
                    let (score, using) = self.parse_similarity_options()?;
                    sim = Some(SimilarityClause {
                        query,
                        score,
                        using,
                    });
                }
                Token::Traverse => {
                    self.advance();
                    let relation = self.expect_ident("relation name")?;
                    // P3-M4 §62: optional DEPTH n (default 1 at lowering).
                    let mut depth = None;
                    if let Token::Depth = &self.current {
                        self.advance();
                        depth = Some(self.parse_nonneg_int("DEPTH count")?);
                    }
                    trav = Some(TraverseClause { relation, depth });
                }
                Token::AsOf | Token::Between | Token::Historical
                | Token::Changeset => {
                    if temporal.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate temporal clause"));
                    }
                    temporal = Some(self.parse_temporal_clause()?);
                }
                Token::Epistemic => {
                    if epistemic.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate epistemic clause"));
                    }
                    self.advance();
                    let mut allowed = vec![self.expect_ident("epistemic status")?];
                    while let Token::Comma = self.current {
                        self.advance();
                        allowed.push(self.expect_ident("epistemic status")?);
                    }
                    epistemic = Some(EpistemicClause { allowed });
                }
                Token::Source => {
                    if provenance.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate provenance clause"));
                    }
                    self.advance();
                    provenance = Some(self.expect_string()?);
                }
                Token::Limit => {
                    if limit.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate limit clause"));
                    }
                    self.advance();
                    limit = Some(self.parse_nonneg_int("LIMIT count")?);
                    if let Token::Offset = self.current {
                        self.advance();
                        offset = Some(self.parse_nonneg_int("OFFSET count")?);
                    }
                }
                Token::Offset => {
                    return Err(unexpected(&self.current, self.line, self.col)
                        .with_hint("OFFSET requires LIMIT"));
                }
                Token::Order => {
                    if order_by.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate ORDER BY clause"));
                    }
                    order_by = Some(self.parse_order_by()?);
                }
                Token::Group => {
                    if group_by.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate GROUP BY clause"));
                    }
                    group_by = Some(self.parse_group_by()?);
                }
                // P5-M6 (ND-06): LEFT is the optional join-kind prefix.
                Token::Left => {
                    if join.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate JOIN clause"));
                    }
                    join = Some(self.parse_join()?);
                }
                Token::Join => {
                    if join.is_some() {
                        return Err(unexpected(&self.current, self.line, self.col)
                            .with_hint("duplicate JOIN clause"));
                    }
                    join = Some(self.parse_join()?);
                }
                Token::Return => {
                    self.advance();
                    return Ok(MatchStatement {
                        entity,
                        predicates: preds,
                        similarity: sim,
                        traverse: trav,
                        temporal,
                        epistemic,
                        provenance,
                        limit,
                        offset,
                        order_by,
                        group_by,
                        join,
                        projection: self.parse_projection()?,
                    });
                }
                Token::Eof => {
                    return Err(eof_err(self.line, self.col).with_hint("add RETURN clause"))
                }
                _ => {
                    return Err(unexpected(&self.current, self.line, self.col).with_hint(
                        "expected WHERE, SIMILAR, TRAVERSE, AS_OF, BETWEEN, HISTORICAL, CHANGESET, EPISTEMIC, SOURCE, LIMIT, ORDER, GROUP, JOIN, or RETURN",
                    ))
                }
            }
        }
    }

    /// v0.3 K2: `AS_OF <time>` | `BETWEEN <time> AND <time>` | `HISTORICAL`.
    /// T-58 (P3-008 LOW): `AS_OF JOURNAL <n>` — the journal-seq clock domain.
    /// G-001 (POC-3): `CHANGESET BETWEEN <a> AND <b>` — generations minted
    /// in the half-open (a, b] commit window.
    fn parse_temporal_clause(&mut self) -> Result<TemporalClause, ParseError> {
        match self.current {
            Token::AsOf => {
                self.advance();
                if let Token::Journal = &self.current {
                    self.advance();
                    Ok(TemporalClause::AsOfJournal(self.parse_time_millis()?))
                } else {
                    Ok(TemporalClause::AsOf(self.parse_time_millis()?))
                }
            }
            Token::Between => {
                self.advance();
                let from = self.parse_time_millis()?;
                self.expect(Token::And)?;
                let to = self.parse_time_millis()?;
                if from >= to {
                    return Err(diagnostics::invalid_temporal_range(self.line, self.col));
                }
                Ok(TemporalClause::Between { from, to })
            }
            Token::Historical => {
                self.advance();
                Ok(TemporalClause::Historical)
            }
            Token::Changeset => {
                self.advance();
                self.expect(Token::Between)?;
                let from = self.parse_time_millis()?;
                self.expect(Token::And)?;
                let to = self.parse_time_millis()?;
                if from >= to {
                    return Err(diagnostics::invalid_temporal_range(self.line, self.col));
                }
                Ok(TemporalClause::Changeset { from, to })
            }
            _ => unreachable!("parse_temporal_clause called on non-temporal token"),
        }
    }

    /// P5-M2 (ND-02): `ORDER BY <field> [ASC|DESC] [, <field> [ASC|DESC]]*`.
    /// Direction binds to the key it follows (kq002).
    fn parse_order_by(&mut self) -> Result<OrderByClause, ParseError> {
        self.expect(Token::Order)?;
        self.expect(Token::By)?;
        let mut keys = vec![self.parse_order_key()?];
        while let Token::Comma = &self.current {
            self.advance();
            keys.push(self.parse_order_key()?);
        }
        Ok(OrderByClause { keys })
    }

    fn parse_order_key(&mut self) -> Result<OrderKey, ParseError> {
        // P5-M5 (ND-05): `count` is the COUNT(*) output name but lexes as a
        // keyword — accept it as an ORDER BY field so aggregate output can
        // be ordered. Other aggregate outputs (`sum(age)`, …) are not
        // expressible in the v1 grammar (no quoting/aliases — documented).
        let field = if let Token::Count = &self.current {
            self.advance();
            "count".to_string()
        } else {
            self.expect_ident("ORDER BY field")?
        };
        let desc = match &self.current {
            Token::Asc => {
                self.advance();
                false
            }
            Token::Desc => {
                self.advance();
                true
            }
            _ => false, // ASC is the default
        };
        Ok(OrderKey { field, desc })
    }

    /// P5-M2 (ND-02): `GROUP BY <item> [, <item>]*` where each item is a
    /// grouping key (bare field) or an aggregate call `FUNC(field)` /
    /// `COUNT(*)`. Mixed in one comma list, like the grammar ships.
    fn parse_group_by(&mut self) -> Result<GroupByClause, ParseError> {
        self.expect(Token::Group)?;
        self.expect(Token::By)?;
        let mut keys = Vec::new();
        let mut aggs = Vec::new();
        loop {
            match &self.current {
                Token::Ident(field) => {
                    let field = field.clone();
                    self.advance();
                    if let Token::LParen = &self.current {
                        // IDENT( — an aggregate call with an unknown function
                        // name (kq003: precise rejection, not a silent key).
                        return Err(expected_err(
                            "aggregate function (COUNT, SUM, AVG, MIN, MAX)",
                            &Token::Ident(field),
                            self.line,
                            self.col,
                        ));
                    }
                    keys.push(field);
                }
                Token::Count | Token::Sum | Token::Avg | Token::Min | Token::Max => {
                    aggs.push(self.parse_agg_call()?);
                }
                _ => {
                    return Err(expected_err(
                        "grouping field or aggregate call",
                        &self.current,
                        self.line,
                        self.col,
                    ))
                }
            }
            if let Token::Comma = &self.current {
                self.advance();
            } else {
                break;
            }
        }
        Ok(GroupByClause { keys, aggs })
    }

    fn parse_agg_call(&mut self) -> Result<AggCall, ParseError> {
        let func = match &self.current {
            Token::Count => AggFunc::Count,
            Token::Sum => AggFunc::Sum,
            Token::Avg => AggFunc::Avg,
            Token::Min => AggFunc::Min,
            Token::Max => AggFunc::Max,
            _ => unreachable!("parse_agg_call on non-aggregate token"),
        };
        self.advance();
        self.expect(Token::LParen)?;
        let field = match &self.current {
            Token::Star => {
                self.advance();
                if func != AggFunc::Count {
                    return Err(
                        expected_err("field name", &Token::Star, self.line, self.col)
                            .with_hint("only COUNT takes '*'"),
                    );
                }
                None
            }
            Token::Ident(f) => {
                let f = f.clone();
                self.advance();
                Some(f)
            }
            _ => {
                return Err(expected_err(
                    "field name or *",
                    &self.current,
                    self.line,
                    self.col,
                ))
            }
        };
        self.expect(Token::RParen)?;
        Ok(AggCall { func, field })
    }

    /// P5-M2 (ND-02): `JOIN <type> ON <left_field> == <right_field>`.
    fn parse_join(&mut self) -> Result<JoinClause, ParseError> {
        // P5-M6 (ND-06): an optional LEFT prefix selects the outer kind.
        let kind = if matches!(self.current, Token::Left) {
            self.advance();
            JoinKind::Left
        } else {
            JoinKind::Inner
        };
        self.expect(Token::Join)?;
        let right_type = self.expect_ident("JOIN type")?;
        self.expect(Token::On)?;
        let left = self.expect_ident("left-side field")?;
        self.expect(Token::Eq)?;
        let right = self.expect_ident("right-side field")?;
        Ok(JoinClause {
            right_type,
            on: JoinOn { left, right },
            kind,
        })
    }

    /// A time argument: epoch millis (`Number`, integer) or an ISO instant
    /// string `"YYYY-MM-DD"` / `"YYYY-MM-DDTHH:MM:SS"` (UTC).
    fn parse_time_millis(&mut self) -> Result<u64, ParseError> {
        match &self.current {
            Token::Number(n) => {
                let n = *n;
                self.advance();
                if n < 0.0 || n.fract() != 0.0 || n >= 9_007_199_254_740_992.0 {
                    return Err(expected_err(
                        "epoch millis (non-negative integer)",
                        &Token::Number(n),
                        self.line,
                        self.col,
                    ));
                }
                Ok(n as u64)
            }
            Token::StringLit(s) => {
                let s = s.clone();
                self.advance();
                iso_to_millis(&s).ok_or_else(|| {
                    expected_err(
                        "ISO instant \"YYYY-MM-DD\" or \"YYYY-MM-DDTHH:MM:SS\" (UTC)",
                        &Token::StringLit(s),
                        self.line,
                        self.col,
                    )
                })
            }
            _ => Err(expected_err(
                "time (epoch millis or ISO string)",
                &self.current,
                self.line,
                self.col,
            )),
        }
    }

    /// A pagination count: whole, non-negative `Number`.
    fn parse_nonneg_int(&mut self, desc: &str) -> Result<usize, ParseError> {
        match &self.current {
            Token::Number(n) => {
                let n = *n;
                self.advance();
                if n < 0.0 || n.fract() != 0.0 || n > usize::MAX as f64 {
                    return Err(expected_err(desc, &Token::Number(n), self.line, self.col));
                }
                Ok(n as usize)
            }
            _ => Err(expected_err(desc, &self.current, self.line, self.col)),
        }
    }

    /// Parse optional `SCORE BM25` and/or `USING EMBEDDING` after `SIMILAR TO "..."`.
    fn parse_similarity_options(
        &mut self,
    ) -> Result<(Option<ScoringMethod>, Option<UsingMethod>), ParseError> {
        let mut score = None;
        let mut using = None;
        loop {
            match &self.current {
                Token::Score => {
                    self.advance();
                    match &self.current {
                        Token::Bm25 => {
                            score = Some(ScoringMethod::Bm25);
                            self.advance();
                        }
                        _ => return Err(expected_err("BM25", &self.current, self.line, self.col)),
                    }
                }
                Token::Using => {
                    self.advance();
                    match &self.current {
                        Token::Embedding => {
                            using = Some(UsingMethod::Embedding);
                            self.advance();
                        }
                        _ => {
                            return Err(expected_err(
                                "EMBEDDING",
                                &self.current,
                                self.line,
                                self.col,
                            ))
                        }
                    }
                }
                _ => break,
            }
        }
        Ok((score, using))
    }

    /// T-71 (POC-4): `a OR b` — lowest precedence, so it gathers the
    /// higher-precedence AND chains as its operands.
    fn parse_or_expr(&mut self) -> Result<Predicate, ParseError> {
        let mut left = self.parse_and_expr()?;
        while let Token::Or = self.current {
            self.advance();
            let right = self.parse_and_expr()?;
            left = Predicate::Or {
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    /// `a AND b` — binds tighter than OR; each operand is one comparison.
    fn parse_and_expr(&mut self) -> Result<Predicate, ParseError> {
        let mut left = self.parse_predicate()?;
        while let Token::And = self.current {
            self.advance();
            let right = self.parse_predicate()?;
            left = Predicate::And {
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_predicate(&mut self) -> Result<Predicate, ParseError> {
        let prop = self.expect_ident("property name")?;
        let op = match &self.current {
            Token::Eq => "eq",
            Token::Neq => "neq",
            Token::Gt => "gt",
            Token::Lt => "lt",
            Token::Gte => "gte",
            Token::Lte => "lte",
            _ => {
                return Err(diagnostics::invalid_operator(
                    &token_name(&self.current),
                    self.line,
                    self.col,
                ))
            }
        };
        self.advance();
        let val = self.parse_expr()?;
        Ok(match op {
            "eq" => Predicate::Eq {
                property: prop,
                value: val,
            },
            "neq" => Predicate::Neq {
                property: prop,
                value: val,
            },
            "gt" => Predicate::Gt {
                property: prop,
                value: val,
            },
            "lt" => Predicate::Lt {
                property: prop,
                value: val,
            },
            "gte" => Predicate::Gte {
                property: prop,
                value: val,
            },
            "lte" => Predicate::Lte {
                property: prop,
                value: val,
            },
            _ => unreachable!(),
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        match &self.current {
            Token::StringLit(s) => {
                let v = s.clone();
                self.advance();
                Ok(Expr::String(v))
            }
            Token::Number(n) => {
                let v = *n;
                self.advance();
                Ok(Expr::Number(v))
            }
            Token::Ident(s) if s == "true" => {
                self.advance();
                Ok(Expr::Bool(true))
            }
            Token::Ident(s) if s == "false" => {
                self.advance();
                Ok(Expr::Bool(false))
            }
            Token::Ident(s) if s == "null" => {
                self.advance();
                Ok(Expr::Null)
            }
            Token::Ident(s) => {
                let hint = format!("quote text values: \"{s}\"");
                Err(expected_err(
                    "expression (string, number, bool, null)",
                    &self.current,
                    self.line,
                    self.col,
                )
                .with_hint(hint))
            }
            _ => Err(expected_err(
                "expression (string, number, bool, null)",
                &self.current,
                self.line,
                self.col,
            )),
        }
    }

    fn parse_projection(&mut self) -> Result<Projection, ParseError> {
        match &self.current {
            Token::Star => {
                self.advance();
                Ok(Projection::Star)
            }
            Token::Explain => {
                self.advance();
                Ok(Projection::Explain)
            }
            Token::Ident(_) => {
                let mut fields = vec![self.expect_ident("field name")?];
                while let Token::Comma = &self.current {
                    self.advance();
                    fields.push(self.expect_ident("field name")?);
                }
                Ok(Projection::Fields(fields))
            }
            _ => Err(expected_err(
                "*, explain, or field names",
                &self.current,
                self.line,
                self.col,
            )),
        }
    }

    fn parse_ingest(&mut self) -> Result<IngestStatement, ParseError> {
        self.expect(Token::Ingest)?;
        let source = self.expect_string()?;
        let (mut et, mut ee, mut br) = (false, false, false);
        loop {
            match &self.current {
                Token::Extract => {
                    self.advance();
                    match &self.current {
                        Token::Tables => {
                            et = true;
                            self.advance();
                        }
                        Token::Entities => {
                            ee = true;
                            self.advance();
                        }
                        _ => {
                            return Err(expected_err(
                                "TABLES or ENTITIES",
                                &self.current,
                                self.line,
                                self.col,
                            ))
                        }
                    }
                }
                Token::Build => {
                    self.advance();
                    self.expect(Token::Relationships)?;
                    br = true;
                }
                Token::Commit => {
                    self.advance();
                    return Ok(IngestStatement {
                        source,
                        extract_tables: et,
                        extract_entities: ee,
                        build_relationships: br,
                    });
                }
                _ => break,
            }
        }
        Ok(IngestStatement {
            source,
            extract_tables: et,
            extract_entities: ee,
            build_relationships: br,
        })
    }

    fn parse_create(&mut self) -> Result<CreateStatement, ParseError> {
        self.expect(Token::Create)?;
        let entity = self.expect_ident("entity name")?;
        let mut props = Vec::new();
        if let Token::Ident(_) = &self.current {
            loop {
                let k = self.expect_ident("property name")?;
                // If the next token is another ident or comma (not ==), the user
                // probably wrote "attr1, attr2" or "attributes name, ..." — missing values.
                if !matches!(&self.current, Token::Eq) {
                    return Err(
                        expected_err("==", &self.current, self.line, self.col).with_hint(format!(
                            "CREATE {} {} == <value>, ... — each property needs a value after ==",
                            entity, k
                        )),
                    );
                }
                self.expect(Token::Eq)?; // unreachable after the check above, kept for safety
                props.push((k, self.parse_expr()?));
                if !matches!(&self.current, Token::Comma) {
                    break;
                }
                self.advance();
            }
        }
        Ok(CreateStatement {
            entity,
            properties: props,
        })
    }

    fn parse_update(&mut self) -> Result<UpdateStatement, ParseError> {
        self.expect(Token::Update)?;
        let entity = self.expect_ident("entity name")?;
        let koid = self.expect_string()?;
        let mut props = Vec::new();
        if let Token::Ident(_) = &self.current {
            loop {
                let k = self.expect_ident("property name")?;
                self.expect(Token::Eq)?;
                props.push((k, self.parse_expr()?));
                if !matches!(&self.current, Token::Comma) {
                    break;
                }
                self.advance();
            }
        }
        Ok(UpdateStatement {
            entity,
            koid,
            properties: props,
        })
    }

    fn parse_delete(&mut self) -> Result<DeleteStatement, ParseError> {
        self.expect(Token::Delete)?;
        Ok(DeleteStatement {
            entity: self.expect_ident("entity name")?,
            koid: self.expect_string()?,
        })
    }
}

// ---------------------------------------------------------------------------
// v0.3 K2: ISO instant parsing (UTC) — "YYYY-MM-DD" or "YYYY-MM-DDTHH:MM:SS"
// ---------------------------------------------------------------------------

/// Parse an ISO date/instant (UTC) to epoch millis. Strict: no fractional
/// seconds, no timezone suffixes; years 1970–9999.
fn iso_to_millis(s: &str) -> Option<u64> {
    let (date, time) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut it = date.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let d: u32 = it.next()?.parse().ok()?;
    if it.next().is_some()
        || !(1970..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || d == 0
        || d > days_in_month(y, m)
    {
        return None;
    }
    let days = days_from_civil(y, m, d);
    let (h, min, sec) = match time {
        None => (0u64, 0u64, 0u64),
        Some(t) => {
            let mut it = t.split(':');
            let h: u64 = it.next()?.parse().ok()?;
            let min: u64 = it.next()?.parse().ok()?;
            let sec: u64 = it.next()?.parse().ok()?;
            if it.next().is_some() || h > 23 || min > 59 || sec > 59 {
                return None;
            }
            (h, min, sec)
        }
    };
    Some((days as u64) * 86_400_000 + h * 3_600_000 + min * 60_000 + sec * 1_000)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m as i64 + 9) % 12; // Mar = 0, ..., Feb = 11
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_match() {
        let mut p = Parser::new("MATCH Person RETURN *");
        match p.parse_statement().unwrap() {
            Statement::Match(m) => {
                assert_eq!(m.entity, "Person");
                assert_eq!(m.projection, Projection::Star);
            }
            _ => panic!(),
        }
    }
    #[test]
    fn parse_match_with_predicate() {
        match Parser::new("MATCH Person WHERE company == \"Visa\" RETURN *")
            .parse_statement()
            .unwrap()
        {
            Statement::Match(m) => assert_eq!(m.predicates.len(), 1),
            _ => panic!(),
        }
    }
    #[test]
    fn parse_match_similar_traverse() {
        match Parser::new("MATCH Person SIMILAR TO \"John\" TRAVERSE managed_by WHERE company == \"Visa\" RETURN explain").parse_statement().unwrap() {
            Statement::Match(m) => { assert!(m.similarity.is_some()); assert!(m.traverse.is_some()); }
            _ => panic!(),
        }
    }
    #[test]
    fn parse_update() {
        match Parser::new("UPDATE Person \"abc\" name == \"Bob\"")
            .parse_statement()
            .unwrap()
        {
            Statement::Update(u) => {
                assert_eq!(u.koid, "abc");
                assert_eq!(u.properties.len(), 1);
            }
            _ => panic!(),
        }
    }
    #[test]
    fn parse_delete() {
        match Parser::new("DELETE Person \"abc\"")
            .parse_statement()
            .unwrap()
        {
            Statement::Delete(d) => assert_eq!(d.koid, "abc"),
            _ => panic!(),
        }
    }
    #[test]
    fn parse_create() {
        match Parser::new("CREATE Person name == \"Alice\", age == 30")
            .parse_statement()
            .unwrap()
        {
            Statement::Create(c) => {
                assert_eq!(c.entity, "Person");
                assert_eq!(c.properties.len(), 2);
            }
            _ => panic!(),
        }
    }
    #[test]
    fn error_has_code_and_hint() {
        let e = Parser::new("BOGUS").parse_statement().unwrap_err();
        assert_eq!(e.code, diagnostics::Code::UnexpectedToken);
        assert!(e.format().contains("AIKOQL1010"));
        assert!(e.hint.is_some());
    }
    #[test]
    fn error_invalid_operator() {
        let e = Parser::new("MATCH Person WHERE name = \"x\" RETURN *")
            .parse_statement()
            .unwrap_err();
        assert_eq!(e.code, diagnostics::Code::InvalidOperator);
        assert!(e.hint.unwrap().contains("=="));
    }

    #[test]
    fn parse_similar_score_bm25() {
        match Parser::new("MATCH Person SIMILAR TO \"John\" SCORE BM25 RETURN *")
            .parse_statement()
            .unwrap()
        {
            Statement::Match(m) => {
                let sim = m.similarity.unwrap();
                assert_eq!(sim.query, "John");
                assert_eq!(sim.score, Some(ScoringMethod::Bm25));
                assert_eq!(sim.using, None);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parse_similar_using_embedding() {
        match Parser::new("MATCH Doc SIMILAR TO \"concept\" USING EMBEDDING RETURN koid")
            .parse_statement()
            .unwrap()
        {
            Statement::Match(m) => {
                let sim = m.similarity.unwrap();
                assert_eq!(sim.query, "concept");
                assert_eq!(sim.score, None);
                assert_eq!(sim.using, Some(UsingMethod::Embedding));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parse_similar_both_bm25_and_embedding() {
        match Parser::new("MATCH X SIMILAR TO \"q\" SCORE BM25 USING EMBEDDING RETURN *")
            .parse_statement()
            .unwrap()
        {
            Statement::Match(m) => {
                let sim = m.similarity.unwrap();
                assert_eq!(sim.score, Some(ScoringMethod::Bm25));
                assert_eq!(sim.using, Some(UsingMethod::Embedding));
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parse_similar_reordered_using_then_score() {
        // USING EMBEDDING before SCORE BM25 should also work.
        match Parser::new("MATCH X SIMILAR TO \"q\" USING EMBEDDING SCORE BM25 RETURN *")
            .parse_statement()
            .unwrap()
        {
            Statement::Match(m) => {
                let sim = m.similarity.unwrap();
                assert_eq!(sim.score, Some(ScoringMethod::Bm25));
                assert_eq!(sim.using, Some(UsingMethod::Embedding));
            }
            _ => panic!(),
        }
    }

    // ---- keyword-named classes: a table `orders` becomes class `Order` ----

    #[test]
    fn a_keyword_is_a_valid_entity_name_with_its_spelling_kept() {
        for name in [
            "Order", "Group", "Update", "Count", "Left", "Match", "Score", "Tables",
        ] {
            let m = parse_match(&format!("MATCH {name} RETURN *"));
            assert_eq!(m.entity, name, "{name}");
        }
        // clause keywords still work after the entity
        let m = parse_match("MATCH Order WHERE total > 5 ORDER BY total DESC LIMIT 3 RETURN *");
        assert_eq!(m.entity, "Order");
        assert!(m.order_by.is_some() && m.limit == Some(3));
    }

    #[test]
    fn a_keyword_is_a_valid_property_in_where_and_order_by() {
        let m =
            parse_match("MATCH Item WHERE group == \"a\" AND order > 2 ORDER BY order RETURN *");
        assert_eq!(m.entity, "Item");
        assert_eq!(
            m.order_by.as_ref().map(|o| o.keys[0].field.as_str()),
            Some("order")
        );
    }

    #[test]
    fn a_keyword_is_a_valid_entity_in_create_update_delete_and_join() {
        assert!(matches!(
            Parser::new("CREATE Order total == 3").parse_statement().unwrap(),
            Statement::Create(c) if c.entity == "Order"
        ));
        assert!(matches!(
            Parser::new("UPDATE Group \"abc\" name == \"x\"").parse_statement().unwrap(),
            Statement::Update(u) if u.entity == "Group"
        ));
        assert!(matches!(
            Parser::new("DELETE Order \"abc\"").parse_statement().unwrap(),
            Statement::Delete(d) if d.entity == "Order"
        ));
    }

    #[test]
    fn a_bare_clause_keyword_where_a_name_is_needed_still_fails_cleanly() {
        // `MATCH` alone, or a clause keyword where nothing can follow, is an error — not a panic
        assert!(Parser::new("MATCH").parse_statement().is_err());
        assert!(Parser::new("MATCH Order WHERE").parse_statement().is_err());
        assert!(Parser::new("MATCH Order ORDER BY")
            .parse_statement()
            .is_err());
    }

    // ---- v0.3 K2: temporal + epistemic clauses ----

    fn parse_match(source: &str) -> MatchStatement {
        match Parser::new(source).parse_statement().unwrap() {
            Statement::Match(m) => m,
            other => panic!("expected Match, got {:?}", other),
        }
    }

    // ---- nothing may follow a statement: a dropped filter must never look like an answer ----

    #[test]
    fn a_clause_written_after_return_is_an_error_not_a_dropped_filter() {
        let e = Parser::new("MATCH DocumentPage RETURN * WHERE page == 1446")
            .parse_statement()
            .unwrap_err()
            .to_string();
        assert!(e.contains("WHERE"), "names the stray clause: {e}");
        assert!(
            e.to_lowercase().contains("before return"),
            "says where it belongs: {e}"
        );
        for tail in ["LIMIT 5", "ORDER BY x", "TRAVERSE r", "HISTORICAL"] {
            let q = format!("MATCH T RETURN * {tail}");
            assert!(
                Parser::new(&q).parse_statement().is_err(),
                "{q} must not parse"
            );
        }
    }

    #[test]
    fn nonsense_after_the_statement_is_an_error() {
        for q in [
            "MATCH T RETURN * BANANA nonsense 123",
            "MATCH T WHERE a == 1 RETURN * extra",
            "MATCH T RETURN a, b stray",
        ] {
            assert!(
                Parser::new(q).parse_statement().is_err(),
                "{q} must not parse"
            );
        }
    }

    #[test]
    fn one_trailing_semicolon_is_allowed_but_a_second_statement_is_not() {
        Parser::new("MATCH T RETURN *;")
            .parse_statement()
            .expect("a trailing semicolon is habit, not an error");
        Parser::new("MATCH T WHERE a == 1 RETURN * ;  ")
            .parse_statement()
            .expect("with whitespace");
        assert!(
            Parser::new("MATCH T RETURN *; MATCH U RETURN *")
                .parse_statement()
                .is_err(),
            "one statement per request"
        );
        assert!(Parser::new("MATCH T RETURN *;;").parse_statement().is_err());
    }

    #[test]
    fn every_well_formed_statement_still_parses() {
        for q in [
            "MATCH T RETURN *",
            "MATCH T WHERE a == 1 RETURN *",
            "MATCH T WHERE a == 1 AND b == \"x\" LIMIT 5 RETURN *",
            "MATCH T RETURN a, b",
            "MATCH T WHERE a == 1 RETURN *   ",
        ] {
            Parser::new(q)
                .parse_statement()
                .unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }

    #[test]
    fn parse_match_as_of_epoch_millis() {
        let m = parse_match("MATCH Person AS_OF 1735689600000 RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::AsOf(1_735_689_600_000)));
        assert_eq!(m.epistemic, None);
    }

    #[test]
    fn parse_match_as_of_iso_date() {
        let m = parse_match("MATCH Person AS_OF \"2026-01-01\" RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::AsOf(1_767_225_600_000)));
    }

    #[test]
    fn parse_match_as_of_iso_instant() {
        let m = parse_match("MATCH Person AS_OF \"2026-08-19T12:30:45\" RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::AsOf(1_787_142_645_000)));
    }

    #[test]
    fn parse_match_between() {
        let m = parse_match("MATCH Person BETWEEN 1000 AND 2000 RETURN *");
        assert_eq!(
            m.temporal,
            Some(TemporalClause::Between {
                from: 1_000,
                to: 2_000,
            })
        );
    }

    #[test]
    fn parse_match_between_rejects_non_increasing_range() {
        let e = Parser::new("MATCH Person BETWEEN 2000 AND 1000 RETURN *")
            .parse_statement()
            .unwrap_err();
        assert_eq!(e.code, diagnostics::Code::InvalidTemporalRange);
    }

    #[test]
    fn parse_match_historical() {
        let m = parse_match("MATCH Person HISTORICAL RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::Historical));
    }

    // G-001 (POC-3): native changeset window — generations minted in the
    // half-open commit window (from, to].
    #[test]
    fn parse_match_changeset_between() {
        let m = parse_match("MATCH device CHANGESET BETWEEN 5000 AND 13000 RETURN *");
        assert_eq!(
            m.temporal,
            Some(TemporalClause::Changeset {
                from: 5_000,
                to: 13_000
            })
        );
    }

    #[test]
    fn parse_match_changeset_rejects_non_increasing_range() {
        let e = Parser::new("MATCH device CHANGESET BETWEEN 2000 AND 1000 RETURN *")
            .parse_statement()
            .unwrap_err();
        assert_eq!(e.code, diagnostics::Code::InvalidTemporalRange);
    }

    #[test]
    fn parse_match_epistemic_filter() {
        let m = parse_match("MATCH Fact EPISTEMIC verified, asserted RETURN *");
        assert_eq!(
            m.epistemic,
            Some(EpistemicClause {
                allowed: vec!["verified".into(), "asserted".into()],
            })
        );
    }

    #[test]
    fn parse_match_duplicate_temporal_is_rejected() {
        assert!(Parser::new("MATCH Person AS_OF 1000 AS_OF 2000 RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_source_clause() {
        let m = parse_match("MATCH Fact SOURCE \"sec-filing\" RETURN *");
        assert_eq!(m.provenance, Some("sec-filing".into()));
    }

    #[test]
    fn parse_match_source_composes_with_temporal() {
        let m = parse_match("MATCH Fact AS_OF 1000 SOURCE \"sec-filing\" RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::AsOf(1_000)));
        assert_eq!(m.provenance, Some("sec-filing".into()));
    }

    #[test]
    fn parse_match_source_requires_string() {
        assert!(Parser::new("MATCH Fact SOURCE 42 RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_duplicate_source_is_rejected() {
        assert!(Parser::new("MATCH Fact SOURCE \"a\" SOURCE \"b\" RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_limit() {
        let m = parse_match("MATCH Fact LIMIT 5 RETURN *");
        assert_eq!(m.limit, Some(5));
        assert_eq!(m.offset, None);
    }

    #[test]
    fn parse_match_limit_offset() {
        let m = parse_match("MATCH Fact LIMIT 5 OFFSET 10 RETURN *");
        assert_eq!(m.limit, Some(5));
        assert_eq!(m.offset, Some(10));
    }

    #[test]
    fn parse_match_offset_without_limit_is_rejected() {
        assert!(Parser::new("MATCH Fact OFFSET 10 RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_duplicate_limit_is_rejected() {
        assert!(Parser::new("MATCH Fact LIMIT 5 LIMIT 6 RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_limit_rejects_negative_and_fractional() {
        assert!(Parser::new("MATCH Fact LIMIT -1 RETURN *")
            .parse_statement()
            .is_err());
        assert!(Parser::new("MATCH Fact LIMIT 2.5 RETURN *")
            .parse_statement()
            .is_err());
        assert!(Parser::new("MATCH Fact LIMIT \"5\" RETURN *")
            .parse_statement()
            .is_err());
    }

    #[test]
    fn parse_match_limit_composes_with_source() {
        let m = parse_match("MATCH Fact SOURCE \"a.md\" LIMIT 3 OFFSET 1 RETURN *");
        assert_eq!(m.provenance, Some("a.md".into()));
        assert_eq!(m.limit, Some(3));
        assert_eq!(m.offset, Some(1));
    }

    #[test]
    fn parse_match_temporal_before_where() {
        // Clause order is free — temporal before WHERE parses fine.
        let m = parse_match("MATCH Person AS_OF 1000 WHERE company == \"Visa\" RETURN *");
        assert_eq!(m.temporal, Some(TemporalClause::AsOf(1_000)));
        assert_eq!(m.predicates.len(), 1);
    }

    #[test]
    fn parse_time_millis_rejects_bad_iso() {
        for bad in [
            "MATCH X AS_OF \"2026-13-01\" RETURN *",          // month 13
            "MATCH X AS_OF \"2026-02-30\" RETURN *",          // Feb 30
            "MATCH X AS_OF \"1969-01-01\" RETURN *",          // pre-epoch
            "MATCH X AS_OF \"2026-01-01T25:00:00\" RETURN *", // hour 25
            "MATCH X AS_OF \"2026-01-01T12:00\" RETURN *",    // missing seconds
            "MATCH X AS_OF \"2026-01-01T12:00:00.5\" RETURN *", // fractional seconds
        ] {
            assert!(
                Parser::new(bad).parse_statement().is_err(),
                "expected rejection: {}",
                bad
            );
        }
    }

    #[test]
    fn parse_time_millis_rejects_fractional_epoch() {
        assert!(Parser::new("MATCH X AS_OF 12.5 RETURN *")
            .parse_statement()
            .is_err());
    }

    // T-61 (POC-3 MINOR/doc): the temporal literal surface — epoch millis
    // integers and strict ISO "YYYY-MM-DD" / "YYYY-MM-DDTHH:MM:SS" (UTC) are
    // the only accepted spellings (MRFC-0010 §5.2). The POC hit the rejected
    // shape (fractional seconds + offset) and found it undocumented; the
    // behavior itself is pinned here so the doc can never drift past it.
    #[test]
    fn parse_time_millis_t61_literal_surface() {
        assert_eq!(
            parse_match("MATCH X AS_OF 1791582896539 RETURN *").temporal,
            Some(TemporalClause::AsOf(1_791_582_896_539)),
        );
        assert_eq!(
            parse_match("MATCH X AS_OF \"2026-10-09\" RETURN *").temporal,
            Some(TemporalClause::AsOf(iso_to_millis("2026-10-09").unwrap())),
        );
        assert_eq!(
            parse_match("MATCH X AS_OF \"2026-10-09T05:15:32\" RETURN *").temporal,
            Some(TemporalClause::AsOf(
                iso_to_millis("2026-10-09T05:15:32").unwrap()
            )),
        );
        assert_eq!(
            parse_match("MATCH X BETWEEN 1791582896000 AND 1791582896539 RETURN *").temporal,
            Some(TemporalClause::Between {
                from: 1_791_582_896_000,
                to: 1_791_582_896_539,
            }),
        );
        // Rejected: the POC's exact shape (fractional + offset), offset alone.
        for bad in [
            "MATCH X AS_OF \"2026-10-09T05:15:32.488000+00:00\" RETURN *",
            "MATCH X AS_OF \"2026-10-09T05:15:32+00:00\" RETURN *",
            "MATCH X BETWEEN \"2026-10-09T05:15:32.488000+00:00\" AND 1791582896539 RETURN *",
        ] {
            assert!(
                Parser::new(bad).parse_statement().is_err(),
                "expected rejection: {}",
                bad
            );
        }
    }

    #[test]
    fn iso_to_millis_known_dates() {
        assert_eq!(iso_to_millis("1970-01-01"), Some(0));
        assert_eq!(iso_to_millis("1970-01-02"), Some(86_400_000));
        assert_eq!(iso_to_millis("2000-01-01"), Some(946_684_800_000));
        // 2000 is a leap year — Feb 29 exists.
        assert_eq!(iso_to_millis("2000-03-01"), Some(951_868_800_000));
        // 2100 is NOT a leap year (century rule).
        assert_eq!(iso_to_millis("2100-03-01"), Some(4_107_542_400_000));
        assert_eq!(iso_to_millis("2000-02-30"), None);
        assert_eq!(iso_to_millis("not-a-date"), None);
    }

    /// AIKOQL-010: a lexer error is named once, and a malformed CREATE or UPDATE says the form
    /// the parser accepts instead of "nothing may follow".
    #[test]
    fn write_diagnostics_name_the_problem_once_and_the_accepted_form() {
        let err = |q: &str| Parser::new(q).parse_statement().unwrap_err().format();
        for (q, ch) in [
            ("CREATE Vacancy {title: \"x\"}", '{'),
            ("CREATE Vacancy @", '@'),
        ] {
            let e = err(q);
            assert!(!e.contains("unexpected unexpected"), "{e}");
            assert!(e.contains(&format!("unexpected character '{ch}'")), "{e}");
            assert!(e.contains("CREATE Vacancy <property> == <value>"), "{e}");
        }
        for q in [
            "CREATE Vacancy title == \"x\" pay == 2",
            "UPDATE Vacancy \"k\" title == \"x\" pay == 2",
        ] {
            let e = err(q);
            assert!(e.contains("separate properties with commas"), "{q}: {e}");
        }
        let e = err("CREATE Vacancy title == analyst");
        assert!(e.contains("quote text values"), "{e}");
        // a statement that is not a write keeps its own hint
        let e = err("MATCH Vacancy RETURN * extra");
        assert!(e.contains("nothing may follow"), "{e}");
    }
}
