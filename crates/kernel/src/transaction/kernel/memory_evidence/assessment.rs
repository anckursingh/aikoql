//! Calibrated selective model assessment. These are caller-supplied scores over
//! immutable evidence; they never change a knowledge object's epistemic status.
use super::*;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MemoryCalibration {
    pub weights: [[f64; 3]; 3],
    pub bias: [f64; 3],
}

impl MemoryCalibration {
    fn validate(&self) -> KResult<()> {
        if self
            .weights
            .iter()
            .flatten()
            .chain(&self.bias)
            .any(|x| !x.is_finite() || x.abs() > 1000.0)
        {
            return Err(invalid("invalid memory calibration coefficients"));
        }
        Ok(())
    }

    fn apply(&self, probabilities: [f64; 3]) -> [f64; 3] {
        let logs = probabilities.map(|p| p.max(1e-8).ln());
        let mut logits = [0.0; 3];
        for (i, row) in self.weights.iter().enumerate() {
            logits[i] = self.bias[i]
                + row
                    .iter()
                    .zip(logs)
                    .map(|(weight, value)| weight * value)
                    .sum::<f64>();
        }
        let maximum = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let values = logits.map(|value| (value - maximum).exp());
        let total = values.iter().sum::<f64>();
        values.map(|value| value / total)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MemoryAssessmentPolicy {
    pub model_id: String,
    pub support_threshold: Option<f64>,
    pub contradiction_threshold: Option<f64>,
    pub calibration: Option<MemoryCalibration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryVerdict {
    Supported,
    Contradicted,
    Conflicted,
    Insufficient,
}

fn verdict(support: bool, contradiction: bool) -> MemoryVerdict {
    match (support, contradiction) {
        (true, true) => MemoryVerdict::Conflicted,
        (true, false) => MemoryVerdict::Supported,
        (false, true) => MemoryVerdict::Contradicted,
        (false, false) => MemoryVerdict::Insufficient,
    }
}

impl MemoryAssessmentPolicy {
    fn validate(&self) -> KResult<()> {
        let valid_model = self
            .model_id
            .rsplit_once('@')
            .is_some_and(|(name, revision)| {
                bounded(name, 512)
                    && revision.len() == 40
                    && revision
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
        if !valid_model
            || [self.support_threshold, self.contradiction_threshold]
                .into_iter()
                .flatten()
                .any(|threshold| !threshold.is_finite() || threshold <= 0.0 || threshold > 1.0)
        {
            return Err(invalid("invalid revision-pinned memory assessment policy"));
        }
        if let Some(calibration) = &self.calibration {
            calibration.validate()?;
        }
        Ok(())
    }

    fn assess(&self, chunks: &[[f64; 3]]) -> KResult<(bool, bool)> {
        if chunks.len() > 512 {
            return Err(invalid("too many memory assessment chunks"));
        }
        let (mut support, mut contradiction) = (false, false);
        for probabilities in chunks {
            if probabilities
                .iter()
                .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
                || (probabilities.iter().sum::<f64>() - 1.0).abs() > 0.01
            {
                return Err(invalid(
                    "memory assessment requires normalized model probabilities",
                ));
            }
            let scores = self
                .calibration
                .as_ref()
                .map_or(*probabilities, |calibration| {
                    calibration.apply(*probabilities)
                });
            support |= self
                .support_threshold
                .is_some_and(|threshold| scores[0] >= threshold);
            contradiction |= self
                .contradiction_threshold
                .is_some_and(|threshold| scores[2] >= threshold);
        }
        Ok((support, contradiction))
    }

    /// Deterministic selective decision over externally computed NLI probabilities.
    /// A disabled threshold never produces that verdict; no qualifying score abstains.
    pub fn classify(&self, chunks: &[[f64; 3]]) -> KResult<MemoryVerdict> {
        self.validate()?;
        let (support, contradiction) = self.assess(chunks)?;
        Ok(verdict(support, contradiction))
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct MemoryScoredEvidence {
    pub koid: String,
    pub version: u64,
    #[serde(default)]
    pub complete: bool,
    pub chunks: Vec<[f64; 3]>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct MemoryAssessmentQuery {
    pub claim: String,
    pub policy: MemoryAssessmentPolicy,
    pub scores: Vec<MemoryScoredEvidence>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct MemoryAssessmentReference {
    pub koid: String,
    pub version: u64,
    pub source_key: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct MemoryAssessmentResult {
    pub verdict: MemoryVerdict,
    pub model_id: String,
    pub claim_sha256: String,
    pub model_assessment: bool,
    pub supporting: Vec<MemoryAssessmentReference>,
    pub contradicting: Vec<MemoryAssessmentReference>,
    pub evaluated_passages: usize,
    pub skipped_passages: usize,
}

impl Kernel {
    fn assess_visible_memory(
        &self,
        subject: &Subject,
        query: &MemoryAssessmentQuery,
    ) -> KResult<MemoryAssessmentResult> {
        let fresh = AuthManager::load(&self.repo)?;
        let mut fresh_masker = fresh.masker(subject);
        let mut masker = self.masker(subject);
        let mut visited = HashSet::new();
        let mut result = MemoryAssessmentResult {
            verdict: MemoryVerdict::Insufficient,
            model_id: query.policy.model_id.clone(),
            claim_sha256: format!("{:x}", Sha256::digest(query.claim.as_bytes())),
            model_assessment: true,
            supporting: vec![],
            contradicting: vec![],
            evaluated_passages: 0,
            skipped_passages: 0,
        };
        for score in &query.scores {
            let id = KOID::from_hex(&score.koid)?;
            if !visited.insert(id) {
                return Err(invalid("duplicate memory assessment evidence"));
            }
            let (support, contradiction) = query.policy.assess(&score.chunks)?;
            let Some(mut ko) =
                self.readable_object(subject, &mut masker, MEMORY_EVIDENCE_TYPE, &id)?
            else {
                return Err(KError::NotFound(id));
            };
            if ko.security.owner != subject.name
                || ko.metadata.tenant != subject.tenant
                || !ko.valid_at(self.clock.millis())
                || !self.memory_writer_recorded(&id)?
                || fresh.authorize(subject, &ko, Action::Read).is_err()
            {
                return Err(KError::NotFound(id));
            }
            if ko.version != score.version {
                return Err(invalid("memory assessment evidence version changed"));
            }
            fresh_masker.apply(&mut ko);
            let Some(source) = text_value(&ko.properties, "source_id") else {
                result.skipped_passages += 1;
                continue;
            };
            if !score.complete
                || score.chunks.is_empty()
                || text_value(&ko.properties, "kind") != Some("observation")
                || text_value(&ko.properties, "content").is_none()
                || ko.evidence().is_empty()
            {
                result.skipped_passages += 1;
                continue;
            }
            result.evaluated_passages += 1;
            let reference = MemoryAssessmentReference {
                koid: id.to_hex(),
                version: ko.version,
                source_key: source_identity(source),
            };
            if support {
                result.supporting.push(reference.clone());
            }
            if contradiction {
                result.contradicting.push(reference);
            }
        }
        result.verdict = verdict(
            !result.supporting.is_empty(),
            !result.contradicting.is_empty(),
        );
        Ok(result)
    }

    /// Check current visibility and exact immutable evidence versions before applying a pinned,
    /// caller-supplied model policy. Returns a diagnostic, never a truth or verification mutation.
    pub fn assess_memory_evidence(
        &self,
        subject: Subject,
        query: &MemoryAssessmentQuery,
    ) -> KResult<MemoryAssessmentResult> {
        if !bounded(&query.claim, 16384)
            || query.scores.len() > 100
            || query
                .scores
                .iter()
                .map(|score| score.chunks.len())
                .sum::<usize>()
                > 4096
        {
            return Err(invalid("invalid memory assessment request"));
        }
        query.policy.validate()?;
        for _ in 0..4 {
            let head = self.journal_head()?;
            let generation = self.memory_auth_generation.load(Ordering::Acquire);
            let result = self.assess_visible_memory(&subject, query)?;
            if self.journal_head()? == head
                && self.memory_auth_generation.load(Ordering::Acquire) == generation
            {
                return Ok(result);
            }
        }
        Err(KError::Retryable(
            "memory assessment evidence changed during lookup".into(),
        ))
    }
}
