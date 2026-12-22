//! Aikoql Runtime — physical-plan interpreter for Knowledge IR.
//!
//! Executes `IrPlan` operators against the Knowledge Kernel. v1 is a
//! tree-walking interpreter over a linear pipeline; bytecode compilation
//! and parallel execution land post-1.0 (per Architecture Review R11).
//!
//! MRFC-0005 §Runtime Layer: executes plans, schedules operators,
//! coordinates with the kernel. The interpreter is the runtime.

use aikoql_kernel::ir::*;
use aikoql_kernel::knowledge::kom::*;
use aikoql_kernel::knowledge::scoring::{cosine, jaccard, ko_text, tokenize};
use aikoql_kernel::transaction::kernel::{
    Fusion, Kernel, KnowledgeContext, PropertyFilter, SimilarityQuery, Subject,
};
use std::borrow::Cow;
use std::cmp::Ordering;

pub mod backend;
pub mod cbo;
pub mod plan_oracle;
pub mod streaming;
pub mod zones;

// ---------------------------------------------------------------------------
// Value comparison helper
// ---------------------------------------------------------------------------

/// Compare two `Value`s for range predicates. Returns `None` for
/// incomparable types (e.g., Text vs Int).
/// The ORDER BY order of two rows: by each key in turn, a missing value first, DESC reversed.
pub fn compare_by_keys(keys: &[SortKey], x: &PropertyMap, y: &PropertyMap) -> Ordering {
    for k in keys {
        let o = match (x.get(&k.field), y.get(&k.field)) {
            (Some(a), Some(b)) => compare_values(Some(a), Some(b)).unwrap_or(Ordering::Equal),
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
        };
        if o != Ordering::Equal {
            return if k.desc { o.reverse() } else { o };
        }
    }
    Ordering::Equal
}

pub fn compare_values(a: Option<&Value>, b: Option<&Value>) -> Option<Ordering> {
    let (a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        _ => return None,
    };
    match (a, b) {
        (Value::Int(ai), Value::Int(bi)) => ai.partial_cmp(bi),
        (Value::Float(af), Value::Float(bf)) => af.partial_cmp(bf),
        // T-32: promote across the Int/Float boundary (same rule as the
        // kernel's compare_values) — JSON floats stored via remember vs
        // integral query literals must compare, not fail closed on type.
        (Value::Int(ai), Value::Float(bf)) => (*ai as f64).partial_cmp(bf),
        (Value::Float(af), Value::Int(bi)) => af.partial_cmp(&(*bi as f64)),
        (Value::Text(at), Value::Text(bt)) => Some(at.cmp(bt)),
        (Value::Bool(ab), Value::Bool(bb)) => Some(ab.cmp(bb)),
        _ => None, // type mismatch
    }
}

/// Equality with the same numeric promotion as `compare_values`; falls back
/// to derived `PartialEq` for shapes comparison does not order (List, Map,
/// Bytes). Keeps Neq the exact negation of Eq on every pair.
fn values_equal(a: Option<&Value>, b: Option<&Value>) -> bool {
    match compare_values(a, b) {
        Some(o) => o == Ordering::Equal,
        None => a == b,
    }
}

/// JOIN accepts canonical decimal integer text from imported SQLite columns.
/// Other type boundaries remain exact, and SQL NULL cannot form a join key.
fn join_key(value: Option<&Value>) -> Option<Cow<'_, Value>> {
    let value = value?;
    match value {
        Value::Null => None,
        Value::Text(text) if text.len() <= 20 => match text.parse::<i64>() {
            Ok(number) if number.to_string() == *text => Some(Cow::Owned(Value::Int(number))),
            _ => Some(Cow::Borrowed(value)),
        },
        other => Some(Cow::Borrowed(other)),
    }
}

/// EXE-006: apply LIMIT/OFFSET over a deterministic row order — skip
/// `offset` rows, then keep at most `limit`. Preserves relative order, so
/// pages concatenated in query order reconstruct the unpaged rowset.
fn skip_take<T>(v: Vec<T>, offset: usize, limit: usize) -> Vec<T> {
    v.into_iter().skip(offset).take(limit).collect()
}

/// The shared predicate test for one KO — the materializing Filter arm and
/// the P5-M4 streaming FilterOperator both route through here (one place).
pub(crate) fn row_matches(ko: &KnowledgeObject, predicates: &[Predicate]) -> bool {
    predicates.iter().all(|p| row_matches_one(ko, p))
}

/// One predicate tree node (T-71): comparisons evaluate against the row's
/// properties; And/Or combine recursively — Or is a real disjunction.
fn row_matches_one(ko: &KnowledgeObject, p: &Predicate) -> bool {
    match p {
        Predicate::Cmp {
            property,
            op,
            value,
        } => {
            let val = ko.properties.get(property);
            match op {
                PredOp::Eq => values_equal(val, Some(value)),
                PredOp::Neq => !values_equal(val, Some(value)),
                PredOp::Gt => compare_values(val, Some(value)) == Some(Ordering::Greater),
                PredOp::Lt => compare_values(val, Some(value)) == Some(Ordering::Less),
                PredOp::Gte => matches!(
                    compare_values(val, Some(value)),
                    Some(Ordering::Greater) | Some(Ordering::Equal)
                ),
                PredOp::Lte => matches!(
                    compare_values(val, Some(value)),
                    Some(Ordering::Less) | Some(Ordering::Equal)
                ),
            }
        }
        Predicate::And(l, r) => row_matches_one(ko, l) && row_matches_one(ko, r),
        Predicate::Or(l, r) => row_matches_one(ko, l) || row_matches_one(ko, r),
    }
}

// ---------------------------------------------------------------------------
// P5-M5 (ND-05): aggregation helpers
// ---------------------------------------------------------------------------

/// The aggregate-call name in a group row: `count` for COUNT(*), `func(field)`
/// otherwise (e.g. `sum(age)`).
pub fn agg_name(func: &AggFunc, field: &Option<String>) -> String {
    let f = match func {
        AggFunc::Count => "count",
        AggFunc::Sum => "sum",
        AggFunc::Avg => "avg",
        AggFunc::Min => "min",
        AggFunc::Max => "max",
    };
    match field {
        None => f.to_string(),
        Some(field) => format!("{f}({field})"),
    }
}

/// One aggregate call over one group's rows. SQL-style null handling:
/// SUM/AVG/MIN/MAX ignore Null (missing fields included), COUNT(*) counts
/// rows, COUNT(field) counts non-null values. Numeric folds promote Int+
/// Float to Float; anything else fails closed (mixed types — ag004). No
/// values for a numeric fold → Null (the null proxy).
fn aggregate_value(
    func: AggFunc,
    field: &Option<String>,
    rows: &[&KnowledgeObject],
) -> KResult<Value> {
    let vals: Vec<&Value> = match field {
        Some(f) => rows
            .iter()
            .filter_map(|ko| ko.properties.get(f))
            .filter(|v| **v != Value::Null)
            .collect(),
        None => Vec::new(),
    };
    match func {
        AggFunc::Count => Ok(match field {
            None => Value::Int(rows.len() as i64),
            Some(_) => Value::Int(vals.len() as i64),
        }),
        AggFunc::Sum | AggFunc::Avg => {
            // i128 holds any count of i64 rows; the 64-bit rule applies only to an all-integer
            // fold, so a Float anywhere in the group makes it a Float whatever the order
            let mut ints: i128 = 0;
            let mut floats: f64 = 0.0;
            let mut any_float = false;
            let mut n: usize = 0;
            for v in &vals {
                match v {
                    Value::Int(i) => {
                        ints += i128::from(*i);
                        n += 1;
                    }
                    Value::Float(f) => {
                        floats += f;
                        n += 1;
                        any_float = true;
                    }
                    other => {
                        return Err(KError::InvalidQuery(format!(
                            "aggregate over mixed types: {} is not numeric",
                            other.type_name()
                        )))
                    }
                }
            }
            if n == 0 {
                return Ok(Value::Null);
            }
            let int_sum = if any_float {
                None
            } else {
                Some(i64::try_from(ints).map_err(|_| {
                    KError::InvalidQuery("aggregate overflow: an integer sum past 64 bits".into())
                })?)
            };
            if func == AggFunc::Avg {
                return Ok(Value::Float((ints as f64 + floats) / n as f64));
            }
            Ok(match int_sum {
                Some(i) => Value::Int(i),
                None => Value::Float(ints as f64 + floats),
            })
        }
        AggFunc::Min | AggFunc::Max => {
            let mut best: Option<&Value> = None;
            for v in &vals {
                match best {
                    None => best = Some(v),
                    Some(b) => match compare_values(Some(b), Some(v)) {
                        Some(o)
                            if (func == AggFunc::Min && o == Ordering::Greater)
                                || (func == AggFunc::Max && o == Ordering::Less) =>
                        {
                            best = Some(v)
                        }
                        Some(_) => {}
                        None => {
                            return Err(KError::InvalidQuery(format!(
                                "aggregate over mixed types: {} vs {}",
                                b.type_name(),
                                v.type_name()
                            )))
                        }
                    },
                }
            }
            Ok(best.cloned().unwrap_or(Value::Null))
        }
    }
}

// ---------------------------------------------------------------------------
// Intermediate result set
// ---------------------------------------------------------------------------

/// The result of executing one IR operator. Carries the data type to the
/// next operator in the pipeline.
#[derive(Clone, Debug)]
pub enum RowSet {
    /// Full KnowledgeObjects (from Scan, Filter).
    Objects(Vec<KnowledgeObject>),
    /// Scored results with metadata: (koid, score, type_name, version).
    Scored(Vec<(KOID, f32, String, u64)>),
    /// Traversal hits: (koid, rel_type, depth).
    Traversal(Vec<(KOID, String, usize)>),
    /// P5-M5 (ND-05): aggregate output — one flat property map per group
    /// (group keys plus one entry per aggregate call; `count` for COUNT(*),
    /// `func(field)` otherwise), in first-encounter order.
    Grouped(Vec<PropertyMap>),
    /// P5-M6 (ND-06): join output — one pair per output row: the left object
    /// plus its right-side match. The maps stay separate (no property-name
    /// collision). INNER pairs always carry Some; LEFT keeps unmatched left
    /// rows with None. Order: left rows in scan order, right matches in
    /// right-scan order.
    Joined(Vec<(KnowledgeObject, Option<KnowledgeObject>)>),
}

impl RowSet {
    pub fn into_objects(self) -> KResult<Vec<KnowledgeObject>> {
        match self {
            RowSet::Objects(kos) => Ok(kos),
            _ => Err(KError::InvalidQuery("expected Objects row set".into())),
        }
    }

    pub fn into_scored(self) -> KResult<Vec<(KOID, f32, String, u64)>> {
        match self {
            RowSet::Scored(s) => Ok(s),
            _ => Err(KError::InvalidQuery("expected Scored row set".into())),
        }
    }

    pub fn object_count(&self) -> usize {
        match self {
            RowSet::Objects(kos) => kos.len(),
            RowSet::Grouped(g) => g.len(),
            RowSet::Joined(p) => p.len(),
            _ => 0,
        }
    }

    /// P5-M27 (CodeQL): payload-free shape summary for diagnostics — variant
    /// name + row count only. Panic/log messages must not dump full request
    /// objects or KO payloads (cleartext-sensitive logging).
    pub fn shape(&self) -> String {
        let (name, n) = match self {
            RowSet::Objects(v) => ("Objects", v.len()),
            RowSet::Scored(v) => ("Scored", v.len()),
            RowSet::Traversal(v) => ("Traversal", v.len()),
            RowSet::Grouped(v) => ("Grouped", v.len()),
            RowSet::Joined(v) => ("Joined", v.len()),
        };
        format!("{name} with {n} rows")
    }
}

// ---------------------------------------------------------------------------
// Interpreter
// ---------------------------------------------------------------------------

/// Physical-plan interpreter with state for hybrid search fusion.
///
/// Not stateless — caches the last `Objects` and `Scored` row sets so that
/// `Fuse` can combine the preceding two search results (AnnSearch + TextSearch)
/// in a linear pipeline.
pub struct Interpreter {
    /// Cached objects from the most recent Scan/Filter — reused when a search
    /// op receives Scored input instead of Objects (hybrid pipeline).
    cached_objects: Option<Vec<KnowledgeObject>>,
    /// Subject from the most recent Scan, for BM25 delegation to find_similar.
    cached_subject: Option<Subject>,
    /// The previous scored result, stored for Fuse to combine with the current.
    prev_scored: Option<Vec<(KOID, f32, String, u64)>>,
    /// v0.3 K2: temporal plans own their time semantics (AS_OF/BETWEEN/
    /// HISTORICAL), so the Scan arm skips its default "valid now" filter.
    temporal_mode: bool,
    /// P5-M9 (ND-08): the koid list a PropertyIndex Scan answers from —
    /// precomputed per Scan op, consumed and cleared by the Scan arm.
    assist: Option<Vec<KOID>>,
    /// P5-M18 (ann003): the most recent Scan's type scope and final row count.
    /// AnnSearch delegates to the coordinator only when its input is exactly
    /// that un-narrowed Scan output (a Filter that dropped rows disables the
    /// delegation — arbitrary predicates have no SimilarityQuery translation).
    scan_type: Option<String>,
    scan_len: Option<usize>,
    scan_budget: Option<(usize, std::time::Instant)>,
}

impl Interpreter {
    /// Execute a logical plan — the default entry point (MCP tool, shell,
    /// SDK, certification). P5-M15: cost-optimized first, guarded by M9's
    /// gates — only a covering, verified-clean, fresh-stats property index
    /// over the first Eq filter is selected, and only when strictly cheaper.
    /// Every other plan (incl. any kernel without declared indexes or stats)
    /// executes byte-identical to the pre-M15 physicalization.
    pub fn execute(kernel: &Kernel, plan: &IrPlan) -> KResult<RowSet> {
        Interpreter::execute_with_report(kernel, plan).map(|(rows, _)| rows)
    }

    /// The default path with its decision visible — the cbo-default pin seam
    /// (P5-M15): the rows AND the cost report of the plan that executed.
    pub fn execute_with_report(
        kernel: &Kernel,
        plan: &IrPlan,
    ) -> KResult<(RowSet, cbo::CostReport)> {
        let report = cbo::cost_optimize(kernel, plan)?;
        let rows = Interpreter::execute_physical(kernel, &report.plan)?;
        Ok((rows, report))
    }

    /// Execute the physical plan — the runtime's real entry point since
    /// P5-M3. Each `PhysicalOp` carries its storage/index strategy alongside
    /// the logical op. P5-M9 (ND-08): a Scan flagged `PropertyIndex` answers
    /// from the covering index (the CBO chose it, verified clean) — every
    /// other strategy is informational and the executor dispatches on the op.
    pub fn execute_physical(kernel: &Kernel, plan: &PhysicalPlan) -> KResult<RowSet> {
        Self::execute_physical_inner(kernel, plan, None)
    }

    /// Execute a simple read pipeline with a candidate budget and a
    /// cooperative deadline. Budget exhaustion returns no partial rows.
    pub fn execute_bounded_read(
        kernel: &Kernel,
        plan: &IrPlan,
        candidates: usize,
        deadline: std::time::Instant,
    ) -> KResult<RowSet> {
        if !matches!(plan.operators.first(), Some(IrOp::Scan { .. }))
            || !plan.operators[1..].iter().all(|op| {
                matches!(
                    op,
                    IrOp::Filter { .. } | IrOp::Project { .. } | IrOp::Limit { .. }
                )
            })
        {
            return Err(KError::InvalidQuery("unsupported bounded read plan".into()));
        }
        let plan = PhysicalPlan::from_ops(plan.operators.clone());
        Self::execute_physical_inner(kernel, &plan, Some((candidates, deadline)))
    }

    fn execute_physical_inner(
        kernel: &Kernel,
        plan: &PhysicalPlan,
        scan_budget: Option<(usize, std::time::Instant)>,
    ) -> KResult<RowSet> {
        kernel.refuse_hidden_plan(plan.operators.iter().map(|po| &po.op))?;
        let mut interp = Interpreter {
            cached_objects: None,
            cached_subject: None,
            prev_scored: None,
            temporal_mode: plan
                .operators
                .iter()
                .any(|po| matches!(po.op, IrOp::Temporal { .. })),
            assist: None,
            scan_type: None,
            scan_len: None,
            scan_budget,
        };
        let mut rows = RowSet::Objects(Vec::new());
        // P5-M21 (PR6 P0-07): re-pin before serving an index assist — the
        // head must be exactly the one the optimizer pinned (applied_seq ==
        // pinned head) or the scan falls back to the full scan, which
        // answers the committed truth. O(1): the head seq IS the journal
        // length (the M17b watermark contract). pinned_head 0 = a plan the
        // CBO never assisted, and PropertyIndex only ever appears with the
        // pin set.
        let exec_head = if plan.pinned_head != 0 {
            Some(kernel.journal_head()?.0)
        } else {
            None
        };
        for (i, po) in plan.operators.iter().enumerate() {
            interp.check_read_deadline()?;
            // AG-21b: the assist re-reads the unapplied tail at execution
            // time (patched_eq), so a commit since the plan was pinned no
            // longer forces the full scan — the patch covers it
            if po.strategy == Strategy::PropertyIndex && exec_head.is_some() {
                interp.assist = cbo::scan_assist(kernel, &plan.operators, i)?;
            }
            rows = interp.exec_op(kernel, &po.op, rows)?;
            interp.assist = None;
        }
        interp.check_read_deadline()?;
        Ok(rows)
    }

    fn check_read_deadline(&self) -> KResult<()> {
        if self
            .scan_budget
            .is_some_and(|(_, deadline)| std::time::Instant::now() >= deadline)
        {
            return Err(KError::Cancelled);
        }
        Ok(())
    }

    fn bounded_scan(
        &self,
        kernel: &Kernel,
        subject: &Subject,
        ty: &str,
        cap: usize,
    ) -> KResult<Vec<KnowledgeObject>> {
        let koids = kernel
            .type_koids_page_for(subject, ty, None, cap.saturating_add(1))?
            .koids;
        if koids.len() > cap {
            return Err(KError::InvalidQuery(
                "bounded read candidate budget exceeded".into(),
            ));
        }
        let at = kernel.snapshot_now();
        let mut rows = Vec::new();
        for batch in koids.chunks(64) {
            self.check_read_deadline()?;
            rows.extend(kernel.scan_by_type_range_at(subject, ty, batch, at)?);
        }
        self.check_read_deadline()?;
        let current = kernel
            .type_koids_page_for(subject, ty, None, cap.saturating_add(1))?
            .koids;
        self.check_read_deadline()?;
        if current != koids {
            return Err(KError::Cancelled);
        }
        Ok(rows)
    }

    /// The P5-M9 name for the CBO path — P5-M15 made it the default, so this
    /// is now an alias for `execute`, kept for the existing callers.
    pub fn execute_costed(kernel: &Kernel, plan: &IrPlan) -> KResult<RowSet> {
        Interpreter::execute(kernel, plan)
    }

    /// Resolve input to objects: if Scored, use cached objects; otherwise use as-is.
    fn resolve_objects(&self, input: &RowSet) -> KResult<Vec<KnowledgeObject>> {
        match input {
            RowSet::Objects(kos) => Ok(kos.clone()),
            RowSet::Scored(_) => self
                .cached_objects
                .clone()
                .ok_or_else(|| KError::InvalidQuery("no cached objects for search op".into())),
            _ => Err(KError::InvalidQuery(
                "search op requires Objects or Scored input".into(),
            )),
        }
    }

    fn exec_op(&mut self, kernel: &Kernel, op: &IrOp, input: RowSet) -> KResult<RowSet> {
        match op {
            IrOp::Scan {
                type_name,
                subject,
                roles,
                tenant,
            } => {
                // R9: rebuild the full Subject — roles and tenant scope from
                // the planner's hints, not just the bare name.
                let subj = Subject::with_roles(
                    subject,
                    &roles.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
                );
                let subj = match tenant {
                    Some(t) => subj.in_tenant(t),
                    None => subj,
                };
                // P5-M9/M17b: the PropertyIndex assist materializes ONLY the
                // index's koids — per-koid reads through the same
                // readable_object filters as the full scan (payload type
                // re-check, Deleted skip, ACL). O(matched), not O(store);
                // scan_by_type_range walks the type/ index so the koid order
                // matches the full scan — row-for-row parity (cbo_default_001).
                let mut kos = if let Some((cap, _)) = self.scan_budget {
                    self.bounded_scan(kernel, &subj, type_name, cap)?
                } else if self.temporal_mode {
                    // T-64 (G-002): temporal plans enumerate ALL koids of
                    // the type — tombstoned rows included — so AS_OF/
                    // HISTORICAL can reconstruct pre-retraction versions.
                    // The PropertyIndex assist is discarded here: its koid
                    // list resolves through the same Deleted-skipping
                    // readable_checks and would hide tombstoned rows.
                    let _ = self.assist.take();
                    kernel.scan_by_type_temporal(&subj, type_name)?
                } else {
                    match self.assist.take() {
                        Some(koids) => kernel.scan_by_type_range(&subj, type_name, &koids)?,
                        None => kernel.scan_by_type(&subj, type_name)?,
                    }
                };
                // v0.3 K2: default MATCH answers with current truth — facts
                // not valid at "now" stay out of relational results. Temporal
                // plans (AS_OF/BETWEEN/HISTORICAL) handle time themselves.
                if !self.temporal_mode {
                    let now = kernel.clock_now();
                    kos.retain(|ko| ko.valid_at(now));
                }
                self.cached_objects = Some(kos.clone());
                self.cached_subject = Some(subj.clone());
                // P5-M18 (ann003): the delegation baseline — the type scope
                // and count of THIS scan's output, consumed by AnnSearch.
                self.scan_type = Some(type_name.clone());
                self.scan_len = Some(kos.len());
                Ok(RowSet::Objects(kos))
            }
            IrOp::Filter { predicates } => {
                let kos = match input {
                    RowSet::Objects(kos) => kos,
                    _ => return Err(KError::InvalidQuery("Filter requires Object input".into())),
                };
                let filtered: Vec<KnowledgeObject> = kos
                    .into_iter()
                    .filter(|ko| row_matches(ko, predicates))
                    .collect();
                self.cached_objects = Some(filtered.clone());
                Ok(RowSet::Objects(filtered))
            }
            IrOp::Traverse {
                start_koid,
                rel_type,
                depth,
            } => {
                let start_koids: Vec<KOID> = if start_koid.is_empty() {
                    match &input {
                        RowSet::Objects(kos) => kos.iter().map(|ko| ko.koid).collect(),
                        // P5-M13 (ND-13): the similarity legs (SIMILAR/ANN/
                        // Fuse) produce Scored rows — H2/H5/H6 walk the
                        // graph from those hits.
                        RowSet::Scored(s) => s.iter().map(|(koid, ..)| *koid).collect(),
                        _ => {
                            return Err(KError::InvalidQuery(
                                "set-based Traverse requires Object or Scored input".into(),
                            ))
                        }
                    }
                } else {
                    vec![KOID::from_hex(start_koid)
                        .map_err(|e| KError::InvalidObject(format!("invalid koid: {}", e)))?]
                };

                // MVP-KO-003: an edge target whose KO is gone (Erase) or
                // tombstoned (Delete) is a dangling endpoint — traversal must
                // not expose it as a live relationship result.
                // ponytail: per-edge get; join against a liveness snapshot if
                // deep traversals become a perf hotspot.
                let endpoint_live = |target: &KOID| -> bool {
                    let ctx = self
                        .cached_subject
                        .clone()
                        .map(KnowledgeContext::new)
                        .unwrap_or_else(|| KnowledgeContext::new(Subject::new("system")));
                    matches!(
                        kernel.get(ctx, target),
                        Ok(ko) if ko.lifecycle.state != LifecycleState::Deleted
                    )
                };

                // the edges the subject may see: a hidden edge type is a hidden property
                let walker = self
                    .cached_subject
                    .clone()
                    .unwrap_or_else(|| Subject::new("system"));
                let edges_of = |from: &KOID| {
                    kernel.readable_edges(&walker, from, rel_type.as_deref(), Direction::Outbound)
                };
                let mut results = Vec::new();
                let mut visited = std::collections::HashSet::new();
                let mut queue: std::collections::VecDeque<(KOID, usize)> =
                    std::collections::VecDeque::new();

                for start in &start_koids {
                    if !visited.insert(*start) {
                        continue;
                    }
                    if let Ok(edges) = edges_of(start) {
                        for (rt, target) in &edges {
                            if visited.insert(*target) && endpoint_live(target) {
                                results.push((*target, rt.clone(), 1usize));
                                if *depth > 1 {
                                    queue.push_back((*target, 1));
                                }
                            }
                        }
                    }
                }

                while let Some((cur, d)) = queue.pop_front() {
                    if d >= *depth {
                        continue;
                    }
                    if let Ok(next_edges) = edges_of(&cur) {
                        for (rt, target) in next_edges {
                            if visited.insert(target) && endpoint_live(&target) {
                                results.push((target, rt.clone(), d + 1));
                                queue.push_back((target, d + 1));
                            }
                        }
                    }
                }
                Ok(RowSet::Traversal(results))
            }
            IrOp::AnnSearch {
                vector,
                query_text,
                embedding_model,
                k,
            } => {
                // Generate embedding from query_text if no explicit vector.
                let vector = if vector.is_empty() {
                    match query_text.as_deref() {
                        Some(qt) => match kernel.embed_text(qt, embedding_model.as_deref()) {
                            Ok(v) => v,
                            // Graceful degrade: no provider or error -> Jaccard.
                            Err(_) => return self.exec_text_search(kernel, qt, k, &input),
                        },
                        None => {
                            return Err(KError::InvalidQuery(
                                "AnnSearch requires vector or query_text".into(),
                            ));
                        }
                    }
                } else {
                    vector.clone()
                };
                // P5-M18 (ann003): delegate to the kernel's coordinator — the
                // candidate-driven ANN/slim-read path — when the input is
                // exactly the un-narrowed Scan output. The Scan's type scope,
                // subject (roles/tenant), Deleted/ACL/valid-now guards are the
                // coordinator's own. A Filter that dropped rows, or temporal
                // plans (whose Scan keeps historical rows), keep brute force.
                // Empty/err falls through to brute force — the recall guard,
                // same pattern as the TextSearch BM25 arm.
                let delegate = match (&input, &self.scan_type, &self.cached_subject) {
                    (RowSet::Objects(kos), Some(tn), Some(subj))
                        if !self.temporal_mode && self.scan_len == Some(kos.len()) && *k > 0 =>
                    {
                        Some((tn.clone(), subj.clone()))
                    }
                    _ => None,
                };
                if let Some((tn, subj)) = delegate {
                    let q = SimilarityQuery {
                        context: KnowledgeContext::new(subj),
                        filter: Some(PropertyFilter {
                            type_name: Some(tn),
                            required: Vec::new(),
                        }),
                        text: None,
                        vector: Some(vector.clone()),
                        embedding_model: embedding_model.clone(),
                        k: *k,
                        fusion: Fusion::VectorOnly,
                    };
                    if let Ok(results) = kernel.find_similar(q) {
                        if !results.is_empty() {
                            let scored: Vec<(KOID, f32, String, u64)> = results
                                .into_iter()
                                .map(|s| {
                                    (s.ko.koid, s.score, s.ko.metadata.type_name, s.ko.version)
                                })
                                .collect();
                            self.prev_scored = Some(scored.clone());
                            return Ok(RowSet::Scored(scored));
                        }
                    }
                }
                // Shared cosine-scoring path (embedded + explicit vectors).
                let kos = self.resolve_objects(&input)?;
                let model = embedding_model.as_deref();
                let mut scored: Vec<(KOID, f32, String, u64)> = kos
                    .iter()
                    .filter_map(|ko| {
                        let emb = ko.semantic.as_ref()?.embedding.as_ref()?;
                        if let Some(m) = model {
                            let ko_model = ko.semantic.as_ref()?.embedding_model.as_deref()?;
                            if ko_model != m {
                                return None;
                            }
                        }
                        Some((
                            ko.koid,
                            cosine(&vector, emb),
                            ko.metadata.type_name.clone(),
                            ko.version,
                        ))
                    })
                    .collect();
                if scored.is_empty() && !kos.is_empty() {
                    // Device-eval N4: the query vector embedded but no KO in
                    // scope carries one — the semantic catch-up is still
                    // running (or the population was never enriched). Fail
                    // closed: fused text-side scores would masquerade as
                    // vector results. Retry once health reports ready.
                    return Err(KError::Retryable(
                        "semantic enrichment not ready: no KO in scope carries \
                         an embedding — retry after semantic.state == \"ready\""
                            .into(),
                    ));
                }
                scored.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        // justified: NaN score ties deterministically
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.0.cmp(&b.0))
                });
                scored.truncate(*k);
                self.prev_scored = Some(scored.clone());
                Ok(RowSet::Scored(scored))
            }
            IrOp::TextSearch { query, k, scoring } => {
                // BM25 path: delegate to kernel's IndexCoordinator when available.
                if scoring.as_deref() == Some("bm25") {
                    if let Some(ref subj) = self.cached_subject {
                        if let Ok(scored) = kernel.type_scoped_text_search(subj, query, *k) {
                            if !scored.is_empty() {
                                self.prev_scored = Some(scored.clone());
                                return Ok(RowSet::Scored(scored));
                            }
                        }
                    }
                    // Fall through to Jaccard on empty result or error.
                }
                self.exec_text_search(kernel, query, k, &input)
            }
            IrOp::Fuse { mode } => {
                let current = match &input {
                    RowSet::Scored(s) => s.clone(),
                    _ => return Ok(input), // nothing to fuse, pass through
                };
                let prev = match self.prev_scored.take() {
                    Some(p) => p,
                    None => return Ok(RowSet::Scored(current)), // no previous, pass through
                };
                let fused = Self::fuse_scored(&prev, &current, mode);
                Ok(RowSet::Scored(fused))
            }
            IrOp::Temporal { op } => {
                let kos = match input {
                    RowSet::Objects(kos) => kos,
                    _ => {
                        return Err(KError::InvalidQuery(
                            "Temporal requires Object input".into(),
                        ))
                    }
                };
                let subj = self.cached_subject.clone().ok_or_else(|| {
                    KError::InvalidQuery("Temporal requires a Scan subject".into())
                })?;
                let out = match op {
                    // Transaction-time reconstruction: the version committed
                    // at/before `at`. Rows that did not exist yet (or were
                    // already tombstones) are dropped.
                    TemporalOp::AsOf(at) => {
                        let mut out = Vec::new();
                        for ko in &kos {
                            if let Some(v) = kernel.get_as_of(&subj, &ko.koid, *at)? {
                                if v.lifecycle.state != LifecycleState::Deleted {
                                    out.push(v);
                                }
                            }
                        }
                        out
                    }
                    // T-58 (P3-008 LOW): journal-seq clock domain — the ke/
                    // event at seq `n` pins the exact commit instant of the
                    // nth apply, so a corpus replay slices between applies
                    // without synthesizing wall markers.
                    TemporalOp::AsOfJournal(n) => {
                        let mut out = Vec::new();
                        for ko in &kos {
                            if let Some(v) = kernel.get_as_of_journal(&subj, &ko.koid, *n)? {
                                if v.lifecycle.state != LifecycleState::Deleted {
                                    out.push(v);
                                }
                            }
                        }
                        out
                    }
                    // Valid-time overlap with [from, to): half-open. None
                    // bounds are unbounded (None valid_from = -inf, None
                    // valid_to = +inf) — `0` is NOT the semantic representation
                    // of the unbounded past (review P0-2). T-54 (POC B3-2):
                    // a generation retired BY A SUCCESSOR is excluded — its
                    // wall-time valid_to (~1.79e12) overlaps every event-time
                    // window the eval queries, so BETWEEN would keep
                    // answering with the stale value. The discriminator is
                    // the outbound SUPERSEDES edge (created only by
                    // supersede-with-successor): kernel-managed valid-time
                    // closure (no edge) and T-51 retractions stay visible.
                    // T-65 (POC B3-1): a supersede that ASSERTS the closure
                    // instant (extensions.valid_to = the correction op's tx)
                    // stores it on EXT_VALID_TO_ASSERTED — then the retired
                    // generation is enumerated with that closure instead of
                    // skipped, so windows straddling the correction return
                    // both generations. History stays AS_OF-reconstructable;
                    // scan-level only.
                    TemporalOp::Between { from, to } => {
                        let mut out = Vec::new();
                        for ko in kos {
                            // T-64 (G-002): the temporal scan yields Deleted
                            // heads so AS_OF/HISTORICAL can reconstruct —
                            // BETWEEN operates on head rows, and a deleted
                            // KO has no live head row, so it contributes
                            // nothing to any window.
                            if ko.lifecycle.state == LifecycleState::Deleted {
                                continue;
                            }
                            let asserted = ko.valid_to_asserted();
                            if asserted.is_none()
                                && ko.epistemic_status() == EpistemicStatus::Superseded
                                && !kernel
                                    .outbound_edges(&ko.koid, Some(SUPERSEDES))?
                                    .is_empty()
                            {
                                continue;
                            }
                            let vt = asserted.or_else(|| ko.valid_to());
                            if let (Some(vf), Some(t)) = (ko.valid_from(), vt) {
                                if vf >= t {
                                    continue; // zero-duration: valid at nothing
                                }
                            }
                            if ko.valid_from().map(|vf| vf < *to).unwrap_or(true)
                                && vt.map(|t| t > *from).unwrap_or(true)
                            {
                                out.push(ko);
                            }
                        }
                        out
                    }
                    // Historical reconstruction: every committed version of
                    // every scanned KOID, ascending commit order.
                    TemporalOp::Historical => {
                        let mut out = Vec::new();
                        for ko in &kos {
                            for (_ts, v) in kernel.history(&subj, &ko.koid)? {
                                out.push(v);
                            }
                        }
                        out
                    }
                    // G-001 (POC-3): the generations MINTED in the half-open
                    // (from, to] commit window — the native one-call
                    // change-detection delta. The window cuts on the KOID's
                    // creation millis (the physical commit instant), so a
                    // correction's successor counts, a retraction (no new
                    // KOID) and an idempotent replay (same KOID) add nothing,
                    // and a generation minted exactly at `from` is excluded.
                    TemporalOp::Changeset { from, to } => {
                        let mut out = Vec::new();
                        for ko in &kos {
                            // T-64 (G-002): the temporal scan yields Deleted
                            // heads for reconstruction — a deleted KO mints
                            // nothing new inside any window.
                            if ko.lifecycle.state == LifecycleState::Deleted {
                                continue;
                            }
                            let c = ko.koid.created_ms();
                            if c > *from && c <= *to {
                                out.push(ko.clone());
                            }
                        }
                        out
                    }
                };
                self.cached_objects = Some(out.clone());
                Ok(RowSet::Objects(out))
            }
            IrOp::EpistemicFilter { allowed } => {
                let kos = match input {
                    RowSet::Objects(kos) => kos,
                    _ => {
                        return Err(KError::InvalidQuery(
                            "EpistemicFilter requires Object input".into(),
                        ))
                    }
                };
                let out: Vec<KnowledgeObject> = kos
                    .into_iter()
                    .filter(|ko| allowed.iter().any(|s| s == ko.epistemic_status().as_str()))
                    .collect();
                self.cached_objects = Some(out.clone());
                Ok(RowSet::Objects(out))
            }
            IrOp::ProvenanceFilter { source } => {
                let kos = match input {
                    RowSet::Objects(kos) => kos,
                    _ => {
                        return Err(KError::InvalidQuery(
                            "ProvenanceFilter requires Object input".into(),
                        ))
                    }
                };
                let out: Vec<KnowledgeObject> = kos
                    .into_iter()
                    .filter(|ko| ko.evidence().iter().any(|e| e.source_artifact == *source))
                    .collect();
                self.cached_objects = Some(out.clone());
                Ok(RowSet::Objects(out))
            }
            IrOp::Limit { limit, offset } => {
                // EXE-006: trims whatever rowset shape arrives (Objects,
                // Scored, Traversal) — pagination is shape-agnostic.
                Ok(match input {
                    RowSet::Objects(kos) => RowSet::Objects(skip_take(kos, *offset, *limit)),
                    RowSet::Scored(s) => RowSet::Scored(skip_take(s, *offset, *limit)),
                    RowSet::Traversal(t) => RowSet::Traversal(skip_take(t, *offset, *limit)),
                    RowSet::Grouped(g) => RowSet::Grouped(skip_take(g, *offset, *limit)),
                    RowSet::Joined(p) => RowSet::Joined(skip_take(p, *offset, *limit)),
                })
            }
            IrOp::Project { fields } => {
                // P5-M5: projection over aggregate output strips each
                // group's map to the requested fields.
                if let RowSet::Grouped(g) = input {
                    if fields.contains(&"*".to_string()) {
                        return Ok(RowSet::Grouped(g));
                    }
                    return Ok(RowSet::Grouped(
                        g.into_iter()
                            .map(|mut m| {
                                m.retain(|f, _| fields.contains(f));
                                m
                            })
                            .collect(),
                    ));
                }
                // Projection over joined rows filters the left and the joined
                // object independently, keeping the RowSet::Joined shape so
                // result serialization still exposes left fields + "joined".
                if let RowSet::Joined(pairs) = input {
                    if fields.contains(&"*".to_string()) {
                        return Ok(RowSet::Joined(pairs));
                    }
                    let keep = |props: &mut PropertyMap| {
                        props.retain(|k, _| fields.contains(k));
                    };
                    let out = pairs
                        .into_iter()
                        .map(|(mut left, right)| {
                            keep(&mut left.properties);
                            let right = right.map(|mut ro| {
                                keep(&mut ro.properties);
                                ro
                            });
                            (left, right)
                        })
                        .collect();
                    return Ok(RowSet::Joined(out));
                }
                let mut kos = match input {
                    RowSet::Objects(kos) => kos,
                    // §63: Projection after Traverse — Traverse output is
                    // (koid, rel_type, depth) tuples; load the KOs before
                    // projecting (pre-P3-M4 the compiler skipped Project
                    // whenever Traverse was present).
                    RowSet::Traversal(t) => {
                        let subj = self
                            .cached_subject
                            .clone()
                            .unwrap_or_else(|| Subject::new("system"));
                        let mut out = Vec::with_capacity(t.len());
                        for (koid, _, _) in &t {
                            out.push(kernel.get(KnowledgeContext::new(subj.clone()), koid)?);
                        }
                        out
                    }
                    // Device-eval N1: similarity legs (SIMILAR TO / USING
                    // EMBEDDING) produce Scored rows — projection loads the
                    // KO each row refers to, so RETURN <field> works over
                    // both paths.
                    RowSet::Scored(s) => {
                        let subj = self
                            .cached_subject
                            .clone()
                            .unwrap_or_else(|| Subject::new("system"));
                        let mut out = Vec::with_capacity(s.len());
                        for (koid, ..) in &s {
                            out.push(kernel.get(KnowledgeContext::new(subj.clone()), koid)?);
                        }
                        out
                    }
                    _ => return Err(KError::InvalidQuery("Project requires Object input".into())),
                };
                if fields.contains(&"*".to_string()) {
                    return Ok(RowSet::Objects(kos));
                }
                for ko in &mut kos {
                    let mut filtered = PropertyMap::new();
                    for f in fields {
                        if let Some(v) = ko.properties.get(f) {
                            filtered.insert(f.clone(), v.clone());
                        }
                    }
                    ko.properties = filtered;
                }
                Ok(RowSet::Objects(kos))
            }
            // P5-M5 (ND-05): stable multi-key sort over Objects or Grouped.
            // Missing field = Null-first on ASC; incomparable values compare
            // equal (the stable sort keeps their scan order — ag005).
            IrOp::Sort { keys } => Ok(match input {
                RowSet::Objects(mut kos) => {
                    kos.sort_by(|x, y| compare_by_keys(keys, &x.properties, &y.properties));
                    RowSet::Objects(kos)
                }
                RowSet::Grouped(mut g) => {
                    g.sort_by(|x, y| compare_by_keys(keys, x, y));
                    RowSet::Grouped(g)
                }
                // joined rows order by the left row's fields; each keeps its match
                RowSet::Joined(mut p) => {
                    p.sort_by(|x, y| compare_by_keys(keys, &x.0.properties, &y.0.properties));
                    RowSet::Joined(p)
                }
                _ => {
                    return Err(KError::InvalidQuery(
                        "Sort requires Object, Grouped or Joined input".into(),
                    ))
                }
            }),
            // P5-M5 (ND-05): filter-then-aggregate — grouping only ever sees
            // rows that survived Filter (and thus authorization; ag008).
            // Groups keep first-encounter order; a row missing a group key
            // groups under Null; no keys = one global group over all rows
            // (over empty input: one row, count=0, folds Null).
            IrOp::Aggregate { keys, aggs } => {
                let kos = match input {
                    RowSet::Objects(kos) => kos,
                    // one left row per joined row: groups and aggregates read the left fields
                    RowSet::Joined(p) => p.into_iter().map(|(l, _)| l).collect(),
                    _ => {
                        return Err(KError::InvalidQuery(
                            "Aggregate requires Object or Joined input".into(),
                        ))
                    }
                };
                let mut groups: Vec<(Vec<Value>, Vec<&KnowledgeObject>)> = Vec::new();
                if keys.is_empty() {
                    groups.push((Vec::new(), kos.iter().collect()));
                } else {
                    // Value is not Hash — key the map on the derived Debug
                    // form (variant-tagged, injective per value). ponytail:
                    // derive Hash on Value if key hashing ever shows up in a
                    // profile.
                    let mut idx: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::new();
                    for ko in &kos {
                        let key: Vec<Value> = keys
                            .iter()
                            .map(|k| ko.properties.get(k).cloned().unwrap_or(Value::Null))
                            .collect();
                        let khash = format!("{key:?}");
                        let i = match idx.get(&khash) {
                            Some(&i) => i,
                            None => {
                                idx.insert(khash, groups.len());
                                groups.push((key, Vec::new()));
                                groups.len() - 1
                            }
                        };
                        groups[i].1.push(ko);
                    }
                }
                let mut out = Vec::with_capacity(groups.len());
                for (key, rows) in &groups {
                    let mut row = PropertyMap::new();
                    for (k, v) in keys.iter().zip(key) {
                        row.insert(k.clone(), v.clone());
                    }
                    for call in aggs {
                        row.insert(
                            agg_name(&call.func, &call.field),
                            aggregate_value(call.func, &call.field, rows)?,
                        );
                    }
                    out.push(row);
                }
                Ok(RowSet::Grouped(out))
            }
            // P5-M6 (ND-06): nested-loop join — the v1 strategy. The left
            // side is the filtered RowSet from the pipeline; the right side
            // is scanned with the SAME subject/roles/tenant scope (the
            // cross-tenant fail-closed pin, jn006). Null keys never match
            // (SQL semantics, jn005). Hash join is the documented upgrade
            // path — strategy selection lands with the P5-M9 CBO seam.
            IrOp::Join {
                right_type,
                on_left,
                on_right,
                kind,
                also,
            } => {
                let left = match input {
                    RowSet::Objects(kos) => kos,
                    _ => return Err(KError::InvalidQuery("Join requires Object input".into())),
                };
                let subj = self
                    .cached_subject
                    .clone()
                    .ok_or_else(|| KError::InvalidQuery("Join requires a Scan subject".into()))?;
                // every right-hand source, each with the column its rows match on
                let mut sides = Vec::with_capacity(1 + also.len());
                for (ty, on) in std::iter::once((right_type, on_right))
                    .chain(also.iter().map(|s| (&s.right_type, &s.on_right)))
                {
                    let mut rows = kernel.scan_by_type(&subj, ty)?;
                    if !self.temporal_mode {
                        let now = kernel.clock_now();
                        rows.retain(|ko| ko.valid_at(now));
                    }
                    sides.push((on, rows));
                }
                let keyed_sides: Vec<_> = sides
                    .iter()
                    .map(|(on, rows)| {
                        rows.iter()
                            .map(|row| (row, join_key(row.properties.get(*on))))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let mut out = Vec::new();
                for l in &left {
                    let mut matched = false;
                    let lk = join_key(l.properties.get(on_left));
                    for right in &keyed_sides {
                        for (r, rk) in right {
                            if lk.is_some() && lk == *rk {
                                out.push((l.clone(), Some((*r).clone())));
                                matched = true;
                            }
                        }
                    }
                    if !matched && *kind == JoinKind::Left {
                        out.push((l.clone(), None));
                    }
                }
                Ok(RowSet::Joined(out))
            }
            IrOp::Ingest { artifact_ref } => {
                // §62: dispatch to the existing ingestion pipeline — the
                // read → hash → deploy_document flow document_ingest uses,
                // minus the base64/artifact-store step (INGEST's source is
                // already a file path). Extraction stays optional in that
                // flow too; INGEST deploys the Document KO metadata.
                let bytes = std::fs::read(artifact_ref)
                    .map_err(|e| KError::Store(format!("INGEST read {}: {}", artifact_ref, e)))?;
                let hash: String = {
                    use sha2::{Digest, Sha256};
                    Sha256::digest(&bytes)
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect()
                };
                let filename = std::path::Path::new(artifact_ref)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(artifact_ref.as_str())
                    .to_string();
                // ponytail: IngestOp carries no subject — deploy as "system";
                // carry the Scan subject if a future INGEST plan embeds one.
                let subj = self
                    .cached_subject
                    .clone()
                    .unwrap_or_else(|| Subject::new("system"));
                let r = kernel.deploy_document(
                    &filename,
                    "application/octet-stream",
                    &hash,
                    bytes.len() as i64,
                    0,
                    0,
                    "ingested",
                    &subj,
                )?;
                let ctx = KnowledgeContext::new(subj);
                Ok(RowSet::Objects(vec![kernel.get(ctx, &r.koid)?]))
            }
        }
    }

    /// Inline Jaccard text search over the input objects.
    fn exec_text_search(
        &mut self,
        _kernel: &Kernel,
        query: &str,
        k: &usize,
        input: &RowSet,
    ) -> KResult<RowSet> {
        let kos = self.resolve_objects(input)?;
        let q_tokens = tokenize(query);
        let mut scored: Vec<(KOID, f32, String, u64)> = kos
            .iter()
            .map(|ko| {
                let doc_tokens = tokenize(&ko_text(ko));
                (
                    ko.koid,
                    jaccard(&q_tokens, &doc_tokens),
                    ko.metadata.type_name.clone(),
                    ko.version,
                )
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                // justified: NaN score ties deterministically
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(*k);
        // P5-M13 (ND-13): Fuse pairs this leg with the PREVIOUS scored op
        // (the ANN leg). Overwriting prev_scored here fused text-with-text
        // and lost the vector scores (h1 RED). First writer wins: AnnSearch
        // sets it when it runs first; the degrade path (AnnSearch →
        // exec_text_search) has nothing set and records this list.
        if self.prev_scored.is_none() {
            self.prev_scored = Some(scored.clone());
        }
        Ok(RowSet::Scored(scored))
    }

    /// RRF or weighted fusion of two scored result sets.
    fn fuse_scored(
        a: &[(KOID, f32, String, u64)],
        b: &[(KOID, f32, String, u64)],
        mode: &FuseMode,
    ) -> Vec<(KOID, f32, String, u64)> {
        match mode {
            FuseMode::VectorOnly => {
                let mut out = a.to_vec();
                // justified: NaN score ties deterministically
                out.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap_or(Ordering::Equal));
                out
            }
            FuseMode::TextOnly => {
                let mut out = b.to_vec();
                // justified: NaN score ties deterministically
                out.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap_or(Ordering::Equal));
                out
            }
            FuseMode::Weighted { wv, wt } => {
                let bmap: std::collections::BTreeMap<KOID, f32> =
                    b.iter().map(|(koid, s, ..)| (*koid, *s)).collect();
                let mut merged: Vec<(KOID, f32, String, u64)> = a
                    .iter()
                    .map(|(koid, sv, tn, ver)| {
                        let tb = bmap.get(koid).copied().unwrap_or(0.0);
                        (*koid, wv * sv + wt * tb, tn.clone(), *ver)
                    })
                    .collect();
                // Include entries only in b.
                let a_set: std::collections::BTreeSet<KOID> =
                    a.iter().map(|(koid, ..)| *koid).collect();
                for (koid, sb, tn, ver) in b {
                    if !a_set.contains(koid) {
                        merged.push((*koid, *wt * sb, tn.clone(), *ver));
                    }
                }
                merged.sort_by(|x, y| {
                    y.1.partial_cmp(&x.1)
                        // justified: NaN score ties deterministically
                        .unwrap_or(Ordering::Equal)
                        .then_with(|| x.0.cmp(&y.0))
                });
                merged
            }
            FuseMode::Rrf { k0 } => {
                let k0f = *k0 as f32;
                // Build rank maps (1-indexed ranks, only entries with score > 0).
                let rank = |scored: &[(KOID, f32, String, u64)]| -> std::collections::BTreeMap<KOID, usize> {
                    let mut r = std::collections::BTreeMap::new();
                    for (i, (koid, s, ..)) in scored.iter().enumerate() {
                        if *s > 0.0 {
                            r.entry(*koid).or_insert(i + 1);
                        }
                    }
                    r
                };
                let ra = rank(a);
                let rb = rank(b);
                let all_koids: std::collections::BTreeSet<KOID> =
                    ra.keys().chain(rb.keys()).copied().collect();
                let mut merged: Vec<(KOID, f32, String, u64)> = all_koids
                    .into_iter()
                    .map(|koid| {
                        let mut rrf = 0.0f32;
                        if let Some(ra_val) = ra.get(&koid) {
                            rrf += 1.0 / (k0f + 1.0 + *ra_val as f32);
                        }
                        if let Some(rb_val) = rb.get(&koid) {
                            rrf += 1.0 / (k0f + 1.0 + *rb_val as f32);
                        }
                        // Carry type_name/version from whichever set has it.
                        let tn = a
                            .iter()
                            .find(|(k, ..)| *k == koid)
                            .map(|(_, _, tn, _)| tn.clone())
                            .or_else(|| {
                                b.iter()
                                    .find(|(k, ..)| *k == koid)
                                    .map(|(_, _, tn, _)| tn.clone())
                            })
                            // justified: koid is drawn from a/b union keys — fallback is dead code
                            .unwrap_or_default();
                        let ver = a
                            .iter()
                            .find(|(k, ..)| *k == koid)
                            .map(|(_, _, _, v)| *v)
                            .or_else(|| b.iter().find(|(k, ..)| *k == koid).map(|(_, _, _, v)| *v))
                            .unwrap_or(0);
                        (koid, rrf, tn, ver)
                    })
                    .collect();
                merged.sort_by(|x, y| {
                    y.1.partial_cmp(&x.1)
                        // justified: NaN score ties deterministically
                        .unwrap_or(Ordering::Equal)
                        .then_with(|| x.0.cmp(&y.0))
                });
                merged
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime — tokio-backed worker pool for parallel plan execution
// ---------------------------------------------------------------------------

use std::sync::Arc;

/// Manages a tokio runtime for parallel IR plan execution.
pub struct Runtime {
    rt: tokio::runtime::Runtime,
}

impl Runtime {
    pub fn new() -> Self {
        Runtime {
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_name("aikoql-runtime")
                .build()
                // justified: worker-thread allocation failure is unrecoverable;
                // no production callers construct Runtime today (Interpreter only)
                .expect("build tokio runtime"),
        }
    }

    /// Execute multiple plans in parallel. Each plan runs independently
    /// via `spawn_blocking`; results are collected in order.
    pub fn execute_all(&self, kernel: Arc<Kernel>, plans: &[IrPlan]) -> KResult<Vec<RowSet>> {
        let mut handles = Vec::new();
        for plan in plans.iter() {
            let k = kernel.clone();
            let p = plan.clone();
            handles.push(self.rt.spawn_blocking(move || Interpreter::execute(&k, &p)));
        }
        let mut results = Vec::with_capacity(handles.len());
        for h in handles {
            match self.rt.block_on(h) {
                Ok(Ok(rows)) => results.push(rows),
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err(KError::Store("worker panicked".into())),
            }
        }
        Ok(results)
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use aikoql_kernel::{
        Clock, DeriveRequest, Evidence, EvidenceMethod, ManualClock, MemoryEngine, Metadata,
        RememberRequest, SemanticBlock, SupersedeRequest,
    };
    use std::sync::Arc;

    fn mk() -> Kernel {
        let clock = Arc::new(ManualClock::new(20_000));
        Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xCAFE).unwrap()
    }

    /// Auto-advancing clock: models the real wall clock moving between the
    /// two events of one supersede call (unlike ManualClock, which freezes
    /// and would hide the tear the pin must catch).
    struct TickingClock {
        now: std::sync::Mutex<u64>,
    }
    impl Clock for TickingClock {
        fn millis(&self) -> u64 {
            let mut n = self.now.lock().unwrap();
            *n += 1;
            *n
        }
    }

    fn mk_ticking() -> Kernel {
        let clock = Arc::new(TickingClock {
            now: std::sync::Mutex::new(20_000),
        });
        Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xCAFE).unwrap()
    }

    fn create_ko(
        k: &Kernel,
        subj: &Subject,
        type_name: &str,
        props: PropertyMap,
        semantic: Option<SemanticBlock>,
    ) -> KOID {
        k.remember(RememberRequest {
            context: subj.into(),
            koid: None,
            expected_version: Some(0),
            idempotency_key: None,
            metadata: Metadata {
                type_name: type_name.into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        })
        .unwrap()
        .koid
    }

    #[test]
    fn scan_and_filter_plan() {
        let k = mk();
        let alice = Subject::new("alice");

        let mut hot = PropertyMap::new();
        hot.insert("temp".into(), Value::Int(35));
        create_ko(&k, &alice, "fact", hot, None);

        let mut cold = PropertyMap::new();
        cold.insert("temp".into(), Value::Int(10));
        create_ko(&k, &alice, "fact", cold, None);

        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "fact".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::Filter {
                predicates: vec![Predicate::eq("temp", Value::Int(35))],
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Objects(kos) => {
                assert_eq!(kos.len(), 1);
                assert_eq!(kos[0].properties.get("temp"), Some(&Value::Int(35)));
            }
            _ => panic!("expected Objects"),
        }
    }

    #[test]
    fn filter_range_predicates() {
        let k = mk();
        let alice = Subject::new("alice");

        let mut hot = PropertyMap::new();
        hot.insert("temp".into(), Value::Int(35));
        create_ko(&k, &alice, "fact", hot, None);

        let mut cold = PropertyMap::new();
        cold.insert("temp".into(), Value::Int(10));
        create_ko(&k, &alice, "fact", cold, None);

        let mut warm = PropertyMap::new();
        warm.insert("temp".into(), Value::Int(20));
        create_ko(&k, &alice, "fact", warm, None);

        // Gt: temp > 20 → only 35
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "fact".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::Filter {
                predicates: vec![Predicate::gt("temp", Value::Int(20))],
            },
        ]);
        let r = Interpreter::execute(&k, &plan).unwrap();
        assert_eq!(r.object_count(), 1);

        // Gte: temp >= 20 → 35, 20
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "fact".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::Filter {
                predicates: vec![Predicate::gte("temp", Value::Int(20))],
            },
        ]);
        let r = Interpreter::execute(&k, &plan).unwrap();
        assert_eq!(r.object_count(), 2);

        // Lt: temp < 20 → only 10
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "fact".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::Filter {
                predicates: vec![Predicate::lt("temp", Value::Int(20))],
            },
        ]);
        let r = Interpreter::execute(&k, &plan).unwrap();
        assert_eq!(r.object_count(), 1);

        // Lte: temp <= 20 → 10, 20
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "fact".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::Filter {
                predicates: vec![Predicate::lte("temp", Value::Int(20))],
            },
        ]);
        let r = Interpreter::execute(&k, &plan).unwrap();
        assert_eq!(r.object_count(), 2);
    }

    #[test]
    fn filter_numeric_predicates_promote_int_float() {
        // T-32 (DI-006 re-verification): JSON floats land as Value::Float via
        // remember, integral query literals arrive as Value::Int — numeric
        // predicates must promote across the boundary, not fail closed on it.
        let k = mk();
        let alice = Subject::new("alice");

        let mut props = PropertyMap::new();
        props.insert("ts".into(), Value::Float(1.0));
        create_ko(&k, &alice, "event", props, None);
        let mut props = PropertyMap::new();
        props.insert("ts".into(), Value::Float(2.0));
        create_ko(&k, &alice, "event", props, None);
        let mut props = PropertyMap::new();
        props.insert("ts".into(), Value::Float(2.5));
        create_ko(&k, &alice, "event", props, None);
        let mut props = PropertyMap::new();
        props.insert("ts".into(), Value::Int(1));
        create_ko(&k, &alice, "event", props, None);

        let run = |pred: Predicate| {
            let plan = IrPlan::new(vec![
                IrOp::Scan {
                    type_name: "event".into(),
                    subject: "alice".into(),
                    roles: vec![],
                    tenant: None,
                },
                IrOp::Filter {
                    predicates: vec![pred],
                },
            ]);
            Interpreter::execute(&k, &plan).unwrap().object_count()
        };

        assert_eq!(
            run(Predicate::eq("ts", Value::Int(1))),
            2,
            "Float 1.0 == Int 1"
        );
        assert_eq!(
            run(Predicate::lt("ts", Value::Int(2))),
            2,
            "Float 1.0 < Int 2"
        );
        assert_eq!(
            run(Predicate::gte("ts", Value::Int(2))),
            2,
            "Float 2.0/2.5 >= Int 2"
        );
        assert_eq!(
            run(Predicate::eq("ts", Value::Float(1.0))),
            2,
            "Int 1 == Float 1.0"
        );
    }

    #[test]
    fn scan_and_text_search_plan() {
        let k = mk();
        let alice = Subject::new("alice");

        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats are great".into()));
        create_ko(&k, &alice, "note", p1, None);

        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("unrelated fish".into()));
        create_ko(&k, &alice, "note", p2, None);

        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::TextSearch {
                query: "cats".into(),
                k: 5,
                scoring: None,
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert_eq!(scored.len(), 2);
                // "cats are great" should score higher than "unrelated fish"
                assert!(scored[0].1 > scored[1].1);
            }
            _ => panic!("expected Scored"),
        }
    }

    #[test]
    fn parallel_execution() {
        let k = Arc::new(mk());
        let alice = Subject::new("alice");

        // Create KOs for two different types.
        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats".into()));
        create_ko(&k, &alice, "note", p1, None);

        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("dogs".into()));
        create_ko(&k, &alice, "fact", p2, None);

        let plan1 = IrPlan::new(vec![IrOp::Scan {
            type_name: "note".into(),
            subject: "alice".into(),
            roles: vec![],
            tenant: None,
        }]);
        let plan2 = IrPlan::new(vec![IrOp::Scan {
            type_name: "fact".into(),
            subject: "alice".into(),
            roles: vec![],
            tenant: None,
        }]);

        let rt = Runtime::new();
        let results = rt.execute_all(k, &[plan1, plan2]).unwrap();
        assert_eq!(results.len(), 2);
        match &results[0] {
            RowSet::Objects(kos) => assert_eq!(kos.len(), 1),
            _ => panic!("expected Objects"),
        }
        match &results[1] {
            RowSet::Objects(kos) => assert_eq!(kos.len(), 1),
            _ => panic!("expected Objects"),
        }
    }

    // ---- R13: Fuse (RRF / Weighted) tests ----

    #[test]
    fn fuse_rrf_combines_two_scored_sets() {
        use aikoql_kernel::ir::FuseMode;
        let k1 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1").unwrap();
        let k2 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2").unwrap();
        let k3 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3").unwrap();
        let a = vec![
            (k1, 0.9, "note".into(), 1u64),
            (k2, 0.5, "note".into(), 1u64),
        ];
        let b = vec![
            (k2, 0.8, "note".into(), 1u64),
            (k3, 0.3, "note".into(), 1u64),
        ];
        let fused = Interpreter::fuse_scored(&a, &b, &FuseMode::Rrf { k0: 60 });
        // All three koids should appear, sorted by RRF score desc.
        assert_eq!(fused.len(), 3);
        // k2 appears in both lists → highest RRF score.
        assert_eq!(fused[0].0, k2);
        // Scores should be in descending order.
        assert!(fused[0].1 >= fused[1].1);
        assert!(fused[1].1 >= fused[2].1);
    }

    #[test]
    fn fuse_weighted_combines_scores() {
        use aikoql_kernel::ir::FuseMode;
        let k1 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1").unwrap();
        let k2 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2").unwrap();
        let a = vec![(k1, 1.0, "note".into(), 1u64)];
        let b = vec![(k2, 1.0, "note".into(), 1u64)];
        let fused = Interpreter::fuse_scored(&a, &b, &FuseMode::Weighted { wv: 0.7, wt: 0.3 });
        assert_eq!(fused.len(), 2);
        // k1: 0.7*1.0 + 0.3*0 = 0.7; k2: 0.7*0 + 0.3*1.0 = 0.3
        let k1_score = fused.iter().find(|(k, ..)| *k == k1).unwrap().1;
        let k2_score = fused.iter().find(|(k, ..)| *k == k2).unwrap().1;
        assert!((k1_score - 0.7).abs() < 0.001);
        assert!((k2_score - 0.3).abs() < 0.001);
    }

    #[test]
    fn fuse_vector_only_picks_first() {
        use aikoql_kernel::ir::FuseMode;
        let k1 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1").unwrap();
        let k2 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2").unwrap();
        let a = vec![(k1, 0.9, "note".into(), 1u64)];
        let b = vec![(k2, 0.8, "note".into(), 1u64)];
        let fused = Interpreter::fuse_scored(&a, &b, &FuseMode::VectorOnly);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].0, k1);
    }

    #[test]
    fn fuse_text_only_picks_second() {
        use aikoql_kernel::ir::FuseMode;
        let k1 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1").unwrap();
        let k2 = KOID::from_hex("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2").unwrap();
        let a = vec![(k1, 0.9, "note".into(), 1u64)];
        let b = vec![(k2, 0.8, "note".into(), 1u64)];
        let fused = Interpreter::fuse_scored(&a, &b, &FuseMode::TextOnly);
        assert_eq!(fused.len(), 1);
        assert_eq!(fused[0].0, k2);
    }

    #[test]
    fn ann_search_with_query_text_falls_back_to_text() {
        let k = mk();
        let alice = Subject::new("alice");

        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats are great".into()));
        create_ko(&k, &alice, "note", p1, None);

        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("unrelated fish".into()));
        create_ko(&k, &alice, "note", p2, None);

        // AnnSearch with empty vector + query_text → falls back to text search.
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::AnnSearch {
                vector: vec![],
                query_text: Some("cats".into()),
                embedding_model: None,
                k: 5,
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert!(!scored.is_empty());
                // "cats are great" should score higher.
                assert!(scored[0].1 > 0.0);
            }
            _ => panic!("expected Scored"),
        }
    }

    #[test]
    fn text_search_with_bm25_scoring_falls_back_to_jaccard() {
        let k = mk();
        let alice = Subject::new("alice");

        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("machine learning basics".into()));
        create_ko(&k, &alice, "note", p1, None);

        // BM25 scoring without a maintainer → falls back to Jaccard.
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::TextSearch {
                query: "machine learning".into(),
                k: 5,
                scoring: Some("bm25".into()),
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert!(!scored.is_empty());
                assert!(scored[0].1 > 0.0);
            }
            _ => panic!("expected Scored"),
        }
    }

    #[test]
    fn hybrid_ann_then_text_then_fuse_pipeline() {
        let k = mk();
        let alice = Subject::new("alice");

        // Create a KO with both embedding and text content.
        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats are wonderful".into()));
        let emb = vec![0.5; 128]; // dummy 128-dim embedding
        let sem = SemanticBlock {
            embedding: Some(emb.clone()),
            embedding_model: Some("test-model".into()),
            summary: Some("about cats".into()),
            confidence: None,
            source: None,
        };
        create_ko(&k, &alice, "note", p1, Some(sem));

        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("unrelated fish".into()));
        let emb2 = vec![0.1; 128];
        let sem2 = SemanticBlock {
            embedding: Some(emb2.clone()),
            embedding_model: Some("test-model".into()),
            summary: Some("about fish".into()),
            confidence: None,
            source: None,
        };
        create_ko(&k, &alice, "note", p2, Some(sem2));

        // Hybrid plan: Scan → AnnSearch → TextSearch → Fuse
        let query_emb = vec![0.5; 128]; // matches "cats" doc
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::AnnSearch {
                vector: query_emb,
                query_text: None,
                embedding_model: Some("test-model".into()),
                k: 5,
            },
            IrOp::TextSearch {
                query: "cats".into(),
                k: 5,
                scoring: None,
            },
            IrOp::Fuse {
                mode: FuseMode::Rrf { k0: 60 },
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert!(!scored.is_empty(), "hybrid search should return results");
                // The "cats" document should be top-ranked (high vector + text score).
                // Verify the top result has a nonzero score.
                assert!(scored[0].1 > 0.0);
            }
            _ => panic!("expected Scored from hybrid pipeline"),
        }
    }

    #[test]
    fn plain_similar_to_stays_lexical_when_embeddings_exist() {
        let k = mk();
        let alice = Subject::new("alice");

        // A: text-matches the query, but its stored vector is far from it.
        let mut pa = PropertyMap::new();
        pa.insert("body".into(), Value::Text("cats are wonderful".into()));
        let koid_a = create_ko(
            &k,
            &alice,
            "note",
            pa,
            Some(SemanticBlock {
                embedding: Some(vec![0.1; 128]),
                embedding_model: Some("test-model".into()),
                summary: Some("about cats".into()),
                confidence: None,
                source: None,
            }),
        );

        // B: zero text overlap, but its stored vector equals the query
        // vector — a hybrid/vector default would rank B first.
        let mut pb = PropertyMap::new();
        pb.insert("body".into(), Value::Text("unrelated fish".into()));
        let _koid_b = create_ko(
            &k,
            &alice,
            "note",
            pb,
            Some(SemanticBlock {
                embedding: Some(vec![0.5; 128]),
                embedding_model: Some("test-model".into()),
                summary: Some("about fish".into()),
                confidence: None,
                source: None,
            }),
        );

        // Plain SIMILAR TO (no USING EMBEDDING) is lexical by contract —
        // deterministic Jaccard, embeddings ignored even when present.
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::TextSearch {
                query: "cats are great".into(),
                k: 5,
                scoring: None,
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert!(!scored.is_empty(), "plain SIMILAR TO should return results");
                assert_eq!(
                    scored[0].0, koid_a,
                    "plain SIMILAR TO must rank by text (Jaccard), not by stored vectors"
                );
            }
            _ => panic!("expected Scored"),
        }
    }

    #[test]
    fn supersede_is_atomic_at_the_successors_instant() {
        let k = mk_ticking();
        let alice = Subject::new("alice");

        let mut p1 = PropertyMap::new();
        p1.insert("generation".into(), Value::Int(1));
        let old = create_ko(&k, &alice, "identity_link", p1, None);

        let mut p2 = PropertyMap::new();
        p2.insert("generation".into(), Value::Int(2));
        let res = k
            .supersede(SupersedeRequest {
                context: (&alice).into(),
                old,
                type_name: "identity_link".into(),
                properties: p2,
                evidence: vec![Evidence {
                    source_artifact: "datasets/d1/links.csv".into(),
                    location: Some("lnk_d11".into()),
                    revision: None,
                    method: EvidenceMethod::RuntimeObservation,
                    confidence: 0.99,
                }],
                reason: None,
                note: None,
                superseded_by: None,
                observed_at_ms: Some(20_000),
                // T-65: added to SupersedeRequest after this pin was written.
                predecessor_valid_to_ms: None,
                retract: false,
                // T-57: added to SupersedeRequest after this pin was written.
                idempotency_key: None,
            })
            .unwrap();

        // The successor's own commit instant is the pivot: at that instant
        // the predecessor must already be closed — no AS_OF slice may show
        // both generations of the same link (device-eval residual 1).
        let new = res
            .new
            .expect("fresh-successor supersede returns a successor");
        let at = k.get(&alice, &new).unwrap().commit_ts >> 16;
        assert!(
            k.get_as_of(&alice, &res.old, at).unwrap().is_none(),
            "superseded generation still visible at the successor's instant"
        );
        assert!(k.get_as_of(&alice, &new, at).unwrap().is_some());

        // One tick before: the old world only — the successor's Created
        // event must not precede its own instant.
        assert!(k.get_as_of(&alice, &res.old, at - 1).unwrap().is_some());
        assert!(k.get_as_of(&alice, &new, at - 1).unwrap().is_none());
    }

    #[test]
    fn ann_search_with_provider_uses_real_embedding() {
        use aikoql_semantic::provider::MockEmbeddingProvider;
        use std::sync::Arc;

        // Build kernel with a MockEmbeddingProvider wired in.
        let clock = Arc::new(ManualClock::new(20_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xCAFE)
            .unwrap()
            .with_embedding_provider(Arc::new(MockEmbeddingProvider::with_dim(3)));
        let alice = Subject::new("alice");

        // KO with an embedding similar to what MockEmbeddingProvider produces.
        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats are great".into()));
        let sem1 = SemanticBlock {
            embedding: Some(vec![0.1, 0.1, 0.1]), // matches mock ([0.1; 3])
            embedding_model: None,
            summary: None,
            confidence: None,
            source: None,
        };
        create_ko(&k, &alice, "note", p1, Some(sem1));

        // KO with an opposite embedding.
        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("unrelated fish".into()));
        let sem2 = SemanticBlock {
            embedding: Some(vec![-1.0, -1.0, -1.0]), // opposite direction
            embedding_model: None,
            summary: None,
            confidence: None,
            source: None,
        };
        create_ko(&k, &alice, "note", p2, Some(sem2));

        // AnnSearch with query_text → kernel.embed_text("cats") → [0.1; 3].
        // Cosine([0.1,0.1,0.1], [0.1,0.1,0.1]) > cosine([0.1,0.1,0.1], [-1,-1,-1]).
        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::AnnSearch {
                vector: vec![],
                query_text: Some("cats".into()),
                embedding_model: None,
                k: 5,
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert_eq!(
                    scored.len(),
                    2,
                    "both KOs have embeddings, both should match"
                );
                // The "cats" KO (matching embedding) must rank higher.
                assert!(
                    scored[0].1 > scored[1].1,
                    "matching embedding should score higher than opposite: {:?}",
                    scored
                );
            }
            _ => panic!("expected Scored from AnnSearch with provider"),
        }
    }

    // ---- N4 (device-eval): USING EMBEDDING must not silently degrade ----

    fn ann_plan(query: &str) -> IrPlan {
        IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::AnnSearch {
                vector: vec![],
                query_text: Some(query.into()),
                embedding_model: None,
                k: 5,
            },
        ])
    }

    fn mk_with_provider() -> Kernel {
        use aikoql_semantic::provider::MockEmbeddingProvider;
        let clock = Arc::new(ManualClock::new(20_000));
        Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xCAFE)
            .unwrap()
            .with_embedding_provider(Arc::new(MockEmbeddingProvider::with_dim(3)))
    }

    fn unenriched_note(k: &Kernel, alice: &Subject, body: &str) {
        let mut p = PropertyMap::new();
        p.insert("body".into(), Value::Text(body.into()));
        create_ko(k, alice, "note", p, None);
    }

    #[test]
    fn ann_search_errors_when_no_ko_in_scope_has_an_embedding() {
        // N4: the query vector embeds fine (provider attached) but every KO
        // in scope lacks an embedding — the catch-up window. Text-side
        // scores would silently masquerade as vector results, so the query
        // must fail retryable instead.
        let k = mk_with_provider();
        let alice = Subject::new("alice");
        unenriched_note(&k, &alice, "cats are great");
        unenriched_note(&k, &alice, "unrelated fish");

        match Interpreter::execute(&k, &ann_plan("cats")) {
            Err(KError::Retryable(_)) => {}
            other => panic!("expected Retryable, got {other:?}"),
        }
    }

    #[test]
    fn ann_search_readiness_sweep() {
        // Matrix pin over population shapes — the guard fires exactly when
        // the vector side has nothing to answer from, and never otherwise.
        let alice = Subject::new("alice");

        // (provider, enriched, expected): Err = Retryable, Ok = non-empty Scored.
        let cases: Vec<(bool, usize, bool)> = vec![
            (true, 0, true),   // catch-up window: fail closed
            (true, 1, false),  // partial: embedded subset answers
            (true, 2, false),  // ready: full vector answer
            (false, 0, false), // no provider: Jaccard degrade (pre-existing pin)
            (false, 2, false), // no provider: Jaccard degrade
        ];

        for (i, (provider, enriched, expect_err)) in cases.into_iter().enumerate() {
            let k = if provider { mk_with_provider() } else { mk() };
            for n in 0..2 {
                let mut p = PropertyMap::new();
                p.insert("body".into(), Value::Text(format!("note {n}")));
                let sem = if n < enriched {
                    Some(SemanticBlock {
                        embedding: Some(vec![0.1; 3]),
                        embedding_model: None,
                        summary: None,
                        confidence: None,
                        source: None,
                    })
                } else {
                    None
                };
                create_ko(&k, &alice, "note", p, sem);
            }
            let result = Interpreter::execute(&k, &ann_plan("note 0"));
            match (result, expect_err) {
                (Err(KError::Retryable(_)), true) => {}
                (Ok(RowSet::Scored(s)), false) => {
                    assert!(!s.is_empty(), "case {i}: degraded to empty");
                }
                other => panic!("case {i}: expected err={expect_err}, got {other:?}"),
            }
        }
    }

    #[test]
    fn ann_search_without_provider_falls_back_to_jaccard() {
        // Same as ann_search_with_query_text_falls_back_to_text but making the
        // graceful-degrade contract explicit: when no EmbeddingProvider is
        // configured, AnnSearch with query_text uses Jaccard text search.
        let k = mk();
        let alice = Subject::new("alice");

        let mut p1 = PropertyMap::new();
        p1.insert("body".into(), Value::Text("cats are great".into()));
        create_ko(&k, &alice, "note", p1, None);

        let mut p2 = PropertyMap::new();
        p2.insert("body".into(), Value::Text("unrelated fish".into()));
        create_ko(&k, &alice, "note", p2, None);

        let plan = IrPlan::new(vec![
            IrOp::Scan {
                type_name: "note".into(),
                subject: "alice".into(),
                roles: vec![],
                tenant: None,
            },
            IrOp::AnnSearch {
                vector: vec![],
                query_text: Some("cats".into()),
                embedding_model: None,
                k: 5,
            },
        ]);

        let result = Interpreter::execute(&k, &plan).unwrap();
        match result {
            RowSet::Scored(scored) => {
                assert!(!scored.is_empty());
                // "cats are great" should score higher via Jaccard.
                assert!(scored[0].1 > 0.0);
            }
            _ => panic!("expected Scored"),
        }
    }

    // ---- v0.3 K2: temporal + epistemic operators ----

    fn mk_with_clock() -> (Kernel, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(20_000));
        let k = Kernel::open(Arc::new(MemoryEngine::new()), clock.clone(), 0xCAFE).unwrap();
        (k, clock)
    }

    fn fact_with_validity(
        k: &Kernel,
        clock: &ManualClock,
        who: &str,
        prop: &str,
        v: i64,
        valid: Option<(u64, u64)>,
    ) -> KOID {
        let (from, to) = match valid {
            Some((f, t)) => (Some(f), Some(t)),
            None => (None, None),
        };
        fact_with_open_validity(k, clock, who, prop, v, from, to)
    }

    /// Fact with independently-optional bounds: None valid_from = -inf,
    /// None valid_to = +inf (never `0`-as-unbounded — review P0-2).
    /// `valid_to` is kernel-managed (review P0-1): the bound is closed by
    /// the privileged Superseded transition at the closing instant
    /// (`close_valid_time` collapses future starts to a zero-duration
    /// interval — the fixture only uses `from <= to`).
    fn fact_with_open_validity(
        k: &Kernel,
        clock: &ManualClock,
        who: &str,
        prop: &str,
        v: i64,
        from: Option<u64>,
        to: Option<u64>,
    ) -> KOID {
        let mut ext = ExtensionMap::new();
        if let Some(f) = from {
            ext.insert("valid_from".into(), Value::Int(f as i64));
        }
        let mut props = PropertyMap::new();
        props.insert(prop.into(), Value::Int(v));
        let id = k
            .remember(RememberRequest {
                context: Subject::new(who).into(),
                koid: None,
                expected_version: Some(0),
                idempotency_key: None,
                metadata: Metadata {
                    type_name: "fact".into(),
                    tenant: None,
                    schema_version: 1,
                    tags: vec![],
                },
                properties: props,
                semantic: None,
                relationships: vec![],
                security: None,
                extensions: ext,
                origin: Origin::Human,
                note: None,
                referential_policy: ReferentialPolicy::default(),
            })
            .unwrap()
            .koid;
        if let Some(t) = to {
            // The close is stamped at instant `t`; restore the fixture clock
            // afterwards so `now` (default-scan filtering) stays untouched.
            let now = clock.millis();
            clock.set(t);
            k.admin_transition_epistemic(
                Subject::new(who),
                &id,
                EpistemicStatus::Superseded,
                Origin::System,
                None,
                None,
                Some("test fixture: close validity".into()),
            )
            .unwrap();
            clock.set(now);
        }
        id
    }

    fn update_val(k: &Kernel, who: &str, id: KOID, expected: u64, prop: &str, v: i64) {
        let mut props = PropertyMap::new();
        props.insert(prop.into(), Value::Int(v));
        k.remember(RememberRequest {
            context: Subject::new(who).into(),
            koid: Some(id),
            expected_version: Some(expected),
            idempotency_key: None,
            metadata: Metadata {
                type_name: "fact".into(),
                tenant: None,
                schema_version: 1,
                tags: vec![],
            },
            properties: props,
            semantic: None,
            relationships: vec![],
            security: None,
            extensions: ExtensionMap::new(),
            origin: Origin::Human,
            note: None,
            referential_policy: ReferentialPolicy::default(),
        })
        .unwrap();
    }

    fn scan_plan() -> IrPlan {
        IrPlan::new(vec![IrOp::Scan {
            type_name: "fact".into(),
            subject: "alice".into(),
            roles: vec![],
            tenant: None,
        }])
    }

    fn objects(result: RowSet) -> Vec<KnowledgeObject> {
        match result {
            RowSet::Objects(kos) => kos,
            other => panic!("expected Objects, got {}", other.shape()),
        }
    }

    #[test]
    fn shape_carries_no_payloads() {
        let (k, clock) = mk_with_clock();
        fact_with_validity(&k, &clock, "alice", "SECRET-MARKER", 42, None);
        let kos = objects(Interpreter::execute(&k, &scan_plan()).unwrap());
        let s = RowSet::Objects(kos).shape();
        assert!(
            !s.contains("SECRET-MARKER"),
            "shape must stay payload-free: {s}"
        );
        assert!(
            s.contains("Objects") && s.contains("1 rows"),
            "shape names the variant and the row count: {s}"
        );
    }

    #[test]
    fn default_match_excludes_facts_not_valid_now() {
        let (k, clock) = mk_with_clock(); // now = 20_000
        fact_with_validity(&k, &clock, "alice", "a", 1, None); // timeless: included
        fact_with_validity(&k, &clock, "alice", "b", 2, Some((30_000, 40_000))); // future: excluded
        fact_with_validity(&k, &clock, "alice", "c", 3, Some((0, 10_000))); // expired: excluded
        fact_with_validity(&k, &clock, "alice", "d", 4, Some((10_000, 30_000))); // valid now

        let kos = objects(Interpreter::execute(&k, &scan_plan()).unwrap());
        assert_eq!(kos.len(), 2, "timeless and currently-valid facts only");
        let vals: Vec<i64> = kos
            .iter()
            .map(
                |ko| match ko.properties.get("a").or(ko.properties.get("d")) {
                    Some(Value::Int(v)) => *v,
                    other => panic!("unexpected row: {:?}", other),
                },
            )
            .collect();
        assert_eq!(vals, vec![1, 4]);
    }

    #[test]
    fn as_of_reconstructs_committed_versions() {
        let (k, clock) = mk_with_clock();
        let id = fact_with_validity(&k, &clock, "alice", "a", 1, None); // v1 at 20_000
        clock.tick(10_000);
        update_val(&k, "alice", id, 1, "a", 2); // v2 at 30_000

        let as_of = |t: u64| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::Temporal {
                op: TemporalOp::AsOf(t),
            });
            objects(Interpreter::execute(&k, &plan).unwrap())
        };

        // Between the commits: v1.
        let mid = as_of(25_000);
        assert_eq!(mid.len(), 1);
        assert_eq!(mid[0].version, 1);
        assert_eq!(mid[0].properties.get("a"), Some(&Value::Int(1)));
        // After the second commit: v2.
        let late = as_of(35_000);
        assert_eq!(late[0].version, 2);
        // Before creation: nothing.
        assert!(as_of(5_000).is_empty());
    }

    #[test]
    fn between_uses_valid_time_overlap_semantics() {
        let (k, clock) = mk_with_clock();
        fact_with_validity(&k, &clock, "alice", "a", 1, Some((25_000, 35_000))); // overlaps first window
        fact_with_validity(&k, &clock, "alice", "b", 2, None); // timeless: any window
        fact_with_validity(&k, &clock, "alice", "c", 3, Some((0, 10_000))); // long expired

        let between = |from: u64, to: u64| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::Temporal {
                op: TemporalOp::Between { from, to },
            });
            objects(Interpreter::execute(&k, &plan).unwrap())
        };

        // [30_000, 40_000): a overlaps, timeless included, c excluded.
        let rows = between(30_000, 40_000);
        assert_eq!(rows.len(), 2);
        // [35_000, 40_000): half-open — a's valid_to == from, excluded.
        assert_eq!(between(35_000, 40_000).len(), 1);
        // [5_000, 10_000): a not yet valid; c overlaps (valid at 9_999) →
        // included with the timeless fact.
        assert_eq!(between(5_000, 10_000).len(), 2);
    }

    #[test]
    fn between_boundary_matrix_and_unbounded_sides() {
        // Review P0-2/P1-6: a fact valid on [1000, 2000) against the full
        // window matrix, with independently-unbounded sides.
        let (k, clock) = mk_with_clock();
        fact_with_validity(&k, &clock, "alice", "windowed", 1, Some((1_000, 2_000)));
        // valid on (-inf, 1000): valid_to only.
        fact_with_open_validity(&k, &clock, "alice", "past_only", 2, None, Some(1_000));
        // valid on [2000, +inf): valid_from only.
        fact_with_open_validity(&k, &clock, "alice", "future_only", 3, Some(2_000), None);
        // timeless: both bounds None.
        fact_with_validity(&k, &clock, "alice", "timeless", 4, None);

        let between = |from: u64, to: u64| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::Temporal {
                op: TemporalOp::Between { from, to },
            });
            let mut vals: Vec<i64> = objects(Interpreter::execute(&k, &plan).unwrap())
                .iter()
                .filter_map(|ko| match ko.properties.iter().next() {
                    Some((_, Value::Int(v))) => Some(*v),
                    _ => None,
                })
                .collect();
            vals.sort();
            vals
        };

        // [0, 1000): windowed [1000, 2000) only TOUCHES at 1000 — half-open,
        // so excluded; past_only overlaps; timeless included.
        assert_eq!(between(0, 1_000), vec![2, 4]);
        // [1000, 2000): the windowed fact's home window.
        assert_eq!(between(1_000, 2_000), vec![1, 4]);
        // [2000, 3000): windowed touches at 2000 — excluded; future_only
        // included.
        assert_eq!(between(2_000, 3_000), vec![3, 4]);
        // A window spanning everything sees all four facts.
        assert_eq!(between(0, 5_000), vec![1, 2, 3, 4]);
    }

    #[test]
    fn historical_enumerates_all_versions_ascending() {
        let (k, clock) = mk_with_clock();
        let id = fact_with_validity(&k, &clock, "alice", "a", 1, None);
        clock.tick(10_000);
        update_val(&k, "alice", id, 1, "a", 2);
        clock.tick(10_000);
        update_val(&k, "alice", id, 2, "a", 3);

        let mut plan = scan_plan();
        plan.operators.push(IrOp::Temporal {
            op: TemporalOp::Historical,
        });
        let kos = objects(Interpreter::execute(&k, &plan).unwrap());
        assert_eq!(kos.len(), 3, "one row per committed version");
        let versions: Vec<u64> = kos.iter().map(|ko| ko.version).collect();
        assert_eq!(versions, vec![1, 2, 3], "ascending commit order");
    }

    // G-001 (POC-3): CHANGESET enumerates the generations MINTED in the
    // half-open commit window (from, to] — the correction mints a successor
    // generation, the retraction mints nothing, and a generation minted
    // exactly at `from` is excluded. The fixture starts at 20_000 (the
    // catalog bootstrap on open mints at the open-time clock; IdGen is
    // monotonic) and moves FORWARD — every window sits above the open mint.
    #[test]
    fn changeset_enumerates_generations_minted_in_half_open_window() {
        let (k, clock) = mk_with_clock(); // now = 20_000
        clock.set(25_000);
        let a0 = fact_with_validity(&k, &clock, "alice", "a", 1, None); // gen @25_000
        clock.set(26_000);
        let mut sr = SupersedeRequest::new(Subject::new("alice"), a0, "fact");
        let mut props = PropertyMap::new();
        props.insert("a".into(), Value::Int(2));
        sr.properties = props;
        sr.evidence = vec![Evidence {
            source_artifact: "pin".into(),
            location: None,
            revision: None,
            method: EvidenceMethod::TestObservation,
            confidence: 1.0,
        }];
        let res = k.supersede(sr).unwrap(); // successor gen @26_000
        assert!(res.new.is_some());
        clock.set(27_000);
        let b0 = fact_with_validity(&k, &clock, "alice", "b", 3, None); // gen @27_000
        clock.set(28_000);
        let mut rr = SupersedeRequest::new(Subject::new("alice"), b0, "fact");
        rr.retract = true;
        rr.evidence = vec![Evidence {
            source_artifact: "pin".into(),
            location: None,
            revision: None,
            method: EvidenceMethod::TestObservation,
            confidence: 1.0,
        }];
        k.supersede(rr).unwrap(); // mints nothing
        clock.set(30_000);

        let changeset = |from: u64, to: u64| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::Temporal {
                op: TemporalOp::Changeset { from, to },
            });
            let mut vals: Vec<i64> = objects(Interpreter::execute(&k, &plan).unwrap())
                .iter()
                .filter_map(|ko| match ko.properties.iter().next() {
                    Some((_, Value::Int(v))) => Some(*v),
                    _ => None,
                })
                .collect();
            vals.sort();
            vals
        };

        // (25_000, 26_000]: the predecessor minted exactly at `from` is
        // excluded; the successor minted exactly at `to` is included.
        assert_eq!(changeset(25_000, 26_000), vec![2]);
        // (25_000, 27_000]: both generations of the correction pair.
        assert_eq!(changeset(25_000, 27_000), vec![2, 3]);
        // (26_000, 29_000]: the retracted row's own generation still counts —
        // the retraction mints nothing and removes nothing.
        assert_eq!(changeset(26_000, 29_000), vec![3]);
    }

    #[test]
    fn epistemic_filter_selects_by_status() {
        let (k, clock) = mk_with_clock();
        let id = fact_with_validity(&k, &clock, "alice", "a", 1, None);
        fact_with_validity(&k, &clock, "alice", "b", 2, None);
        k.admin_transition_epistemic(
            Subject::new("alice"),
            &id,
            EpistemicStatus::Verified,
            Origin::Human,
            None,
            None,
            None,
        )
        .unwrap();

        let mut plan = scan_plan();
        plan.operators.push(IrOp::EpistemicFilter {
            allowed: vec!["verified".into()],
        });
        let kos = objects(Interpreter::execute(&k, &plan).unwrap());
        assert_eq!(kos.len(), 1);
        assert_eq!(kos[0].epistemic_status(), EpistemicStatus::Verified);
    }

    #[test]
    fn provenance_filter_keeps_kos_by_source_artifact() {
        let (k, _clock) = mk_with_clock();
        let mut d1 = DeriveRequest::new(Subject::new("alice"), "fact");
        d1.evidence = vec![Evidence::new(
            "sec-filing.pdf",
            EvidenceMethod::DocExtraction,
        )];
        k.derive(d1).unwrap();
        let mut d2 = DeriveRequest::new(Subject::new("alice"), "fact");
        d2.evidence = vec![Evidence::new(
            "meeting-notes.md",
            EvidenceMethod::DocExtraction,
        )];
        k.derive(d2).unwrap();
        // a bare remember()d fact carries no evidence → always dropped
        fact_with_validity(&k, &_clock, "alice", "plain", 3, None);

        let run = |source: &str| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::ProvenanceFilter {
                source: source.into(),
            });
            objects(Interpreter::execute(&k, &plan).unwrap())
        };

        assert_eq!(run("sec-filing.pdf").len(), 1);
        assert_eq!(
            run("sec-filing.pdf")[0].evidence()[0].source_artifact,
            "sec-filing.pdf"
        );
        assert_eq!(run("meeting-notes.md").len(), 1);
        // exact match: prefix and absent artifacts yield nothing
        assert!(run("sec-filing").is_empty());
        assert!(run("nope.md").is_empty());
    }

    #[test]
    fn limit_offset_paginates_deterministic_order() {
        let (k, clock) = mk_with_clock();
        for v in 1..=5 {
            fact_with_validity(&k, &clock, "alice", "v", v, None);
        }

        let page = |limit: usize, offset: usize| {
            let mut plan = scan_plan();
            plan.operators.push(IrOp::Limit { limit, offset });
            objects(Interpreter::execute(&k, &plan).unwrap())
                .into_iter()
                .map(|ko| match ko.properties.get("v") {
                    Some(Value::Int(v)) => *v,
                    other => panic!("unexpected row: {:?}", other),
                })
                .collect::<Vec<i64>>()
        };

        let full = page(100, 0);
        assert_eq!(full.len(), 5, "unpaged sees everything");
        let p1 = page(2, 0);
        let p2 = page(2, 2);
        let p3 = page(2, 4);
        // pages are disjoint and their union reconstructs the full order
        let mut union = p1.clone();
        union.extend(p2.iter().chain(p3.iter()));
        assert_eq!(union, full, "pages union == full, same order");
        // boundary behavior
        assert!(page(0, 0).is_empty(), "LIMIT 0 is empty, not an error");
        assert!(page(10, 6).is_empty(), "offset past the end is empty");
        assert_eq!(page(3, 3).len(), 2, "last partial page");
    }
}
