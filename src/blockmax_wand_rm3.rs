// SPDX-License-Identifier: Apache-2.0
//! Exact top-k retrieval for nonnegative learned sparse vectors and feedback.
//! Document IDs are corpus offsets. Impacts and raw token counts are separate:
//! use the same document order in [`SparseIndex`] and [`LanguageModel`].
//! All scores and upper bounds accumulate in increasing term ID order.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};

type Check<T> = Result<T, &'static str>;
pub type DocId = usize;
pub type TermId = usize;
pub type SparseVector = Vec<(TermId, f64)>;
pub const DEFAULT_BLOCK_SIZE: usize = 64;

// Sorting duplicate weights too makes summation independent of input order.
fn canonical(vector: &[(TermId, f64)]) -> Check<SparseVector> {
    let mut sorted = vector.to_vec();
    if sorted.iter().any(|&(_, w)| !w.is_finite() || w < 0.) {
        return Err("expected finite nonnegative sparse weights");
    }
    sorted.retain(|&(_, w)| w > 0.);
    sorted.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut result = Vec::new();
    for group in sorted.chunk_by(|a, b| a.0 == b.0) {
        let weight = group.iter().map(|&(_, w)| w).sum::<f64>();
        if !weight.is_finite() {
            return Err("duplicate term weight overflow");
        }
        result.push((group[0].0, weight));
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Posting {
    pub doc_id: DocId,
    pub impact: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockMax {
    pub block_max_doc_id: DocId,
    pub block_max_impact: f64,
}

#[derive(Debug, Clone)]
pub struct PostingList {
    postings: Vec<Posting>,
    blocks: Vec<BlockMax>,
    block_size: usize,
    term_max_impact: f64,
}

impl PostingList {
    fn new(postings: Vec<Posting>, block_size: usize) -> Self {
        let blocks: Vec<_> = postings
            .chunks(block_size)
            .map(|block| BlockMax {
                block_max_doc_id: block[block.len() - 1].doc_id,
                block_max_impact: block.iter().map(|p| p.impact).fold(0., f64::max),
            })
            .collect();
        let term_max_impact = blocks.iter().map(|b| b.block_max_impact).fold(0., f64::max);
        Self {
            postings,
            blocks,
            block_size,
            term_max_impact,
        }
    }

    pub fn postings(&self) -> &[Posting] {
        &self.postings
    }

    pub fn blocks(&self) -> &[BlockMax] {
        &self.blocks
    }

    pub fn term_max_impact(&self) -> f64 {
        self.term_max_impact
    }

    pub fn cursor(&self) -> PostingCursor<'_> {
        PostingCursor {
            list: self,
            position: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PostingCursor<'a> {
    list: &'a PostingList,
    position: usize,
}

impl PostingCursor<'_> {
    pub fn current(&self) -> Option<Posting> {
        self.list.postings.get(self.position).copied()
    }

    fn block_index(&self, target: DocId) -> usize {
        let first = self.position / self.list.block_size;
        let blocks = &self.list.blocks[first..];
        // Most shallow probes hit the current block. A seek past its end
        // frequently lands in the next one.
        match blocks {
            [here, ..] if here.block_max_doc_id >= target => first,
            [_, next, ..] if next.block_max_doc_id >= target => first + 1,
            _ => first + blocks.partition_point(|b| b.block_max_doc_id < target),
        }
    }

    /// Probe the first remaining block ending at or after target, using only
    /// metadata. The posting position stays unchanged, even on a failed probe.
    pub fn advance_block_to(&self, target: DocId) -> Option<BlockMax> {
        if self.position == self.list.postings.len() {
            return None;
        }
        self.list.blocks.get(self.block_index(target)).copied()
    }

    /// Seek forward to the first remaining posting at or after target.
    /// Binary search touches posting IDs only within the destination block.
    pub fn advance_to(&mut self, target: DocId) -> Option<Posting> {
        let block = self.block_index(target);
        let size = self.list.block_size;
        let len = self.list.postings.len();
        if block == self.list.blocks.len() {
            self.position = len;
        } else {
            let start = (block * size).max(self.position);
            let end = (block * size).saturating_add(size).min(len);
            let remaining = &self.list.postings[start..end];
            self.position = if remaining.first().is_some_and(|p| p.doc_id >= target) {
                start
            } else {
                start + remaining.partition_point(|p| p.doc_id < target)
            };
        }
        self.current()
    }
}

impl Iterator for PostingCursor<'_> {
    type Item = Posting;

    fn next(&mut self) -> Option<Posting> {
        let posting = self.current()?;
        self.position += 1;
        Some(posting)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Hit {
    pub doc_id: DocId,
    pub score: f64,
}

// A better hit compares greater. Treat signed zeros as equal.
fn score_order(a: f64, b: f64) -> Ordering {
    if a == b {
        Ordering::Equal
    } else {
        a.total_cmp(&b)
    }
}

impl Ord for Hit {
    fn cmp(&self, other: &Self) -> Ordering {
        score_order(self.score, other.score).then(other.doc_id.cmp(&self.doc_id))
    }
}

impl PartialOrd for Hit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Hit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Hit {}

struct TopK {
    heap: BinaryHeap<Reverse<Hit>>,
    k: usize,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            k,
        }
    }

    fn competitive(&self, doc_id: DocId, score: f64) -> bool {
        self.heap.len() < self.k
            || self
                .heap
                .peek()
                .is_some_and(|&Reverse(worst)| Hit { doc_id, score } > worst)
    }

    fn offer(&mut self, doc_id: DocId, score: f64) -> Check<()> {
        if !score.is_finite() {
            return Err("sparse dot product overflow");
        }
        if self.heap.len() < self.k {
            self.heap.push(Reverse(Hit { doc_id, score }));
        } else if self.competitive(doc_id, score) {
            if let Some(mut worst) = self.heap.peek_mut() {
                *worst = Reverse(Hit { doc_id, score });
            }
        }
        Ok(())
    }

    fn finish(self, mut stats: PruningStats) -> SearchResult {
        stats.update_ratios();
        let hits = self
            .heap
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(hit)| hit)
            .collect();
        SearchResult { hits, stats }
    }
}

/// Work counters count impact evaluations separately from metadata and ID probes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PruningStats {
    pub docs_scored: usize,
    pub postings_examined: usize,
    pub postings_skipped: usize,
    /// Complete blocks bypassed by seeks or left over at early termination.
    pub blocks_skipped: usize,
    pub pivot_iterations: usize,
    /// Number of BMW bound failures causing a forward seek.
    pub shallow_skips: usize,
    pub exhaustive_postings: usize,
    pub skip_ratio: f64,
    /// Exhaustive / actual impact evaluations, not a wall-clock measurement.
    pub speedup_factor: f64,
}

impl PruningStats {
    fn update_ratios(&mut self) {
        self.postings_skipped = self.exhaustive_postings - self.postings_examined;
        self.skip_ratio = self.postings_skipped as f64 / self.exhaustive_postings.max(1) as f64;
        self.speedup_factor =
            self.exhaustive_postings.max(1) as f64 / self.postings_examined.max(1) as f64;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub stats: PruningStats,
}

#[derive(Debug, Clone)]
pub struct SparseIndex {
    lists: BTreeMap<TermId, PostingList>,
    doc_count: usize,
}

impl SparseIndex {
    pub fn new(documents: &[SparseVector]) -> Check<Self> {
        Self::with_block_size(documents, DEFAULT_BLOCK_SIZE)
    }

    /// Corpus offsets impose strictly increasing IDs. Duplicate terms in a row
    /// or query are summed, and zero weights never produce matches.
    pub fn with_block_size(documents: &[SparseVector], block_size: usize) -> Check<Self> {
        if block_size == 0 {
            return Err("block size must be positive");
        }
        let mut inverted = BTreeMap::<TermId, Vec<Posting>>::new();
        for (doc_id, row) in documents.iter().enumerate() {
            for (term, impact) in canonical(row)? {
                inverted
                    .entry(term)
                    .or_default()
                    .push(Posting { doc_id, impact });
            }
        }
        let lists = inverted
            .into_iter()
            .map(|(term, postings)| (term, PostingList::new(postings, block_size)))
            .collect();
        Ok(Self {
            lists,
            doc_count: documents.len(),
        })
    }

    pub fn doc_count(&self) -> usize {
        self.doc_count
    }

    pub fn posting_list(&self, term: TermId) -> Option<&PostingList> {
        self.lists.get(&term)
    }

    /// Term-at-a-time reference independent of all cursor and pivot logic.
    pub fn exhaustive(&self, query: &[(TermId, f64)], k: usize) -> Check<SearchResult> {
        let query = canonical(query)?;
        let mut top = TopK::new(k);
        let mut stats = PruningStats::default();
        if k == 0 {
            return Ok(top.finish(stats));
        }
        let mut scores = BTreeMap::<DocId, f64>::new();
        for (term, weight) in query {
            if let Some(list) = self.posting_list(term) {
                for posting in &list.postings {
                    *scores.entry(posting.doc_id).or_default() += weight * posting.impact;
                }
                stats.exhaustive_postings += list.postings.len();
            }
        }
        stats.docs_scored = scores.len();
        stats.postings_examined = stats.exhaustive_postings;
        for (doc_id, score) in scores {
            top.offer(doc_id, score)?;
        }
        Ok(top.finish(stats))
    }

    /// Weak-AND with global term bounds (Broder et al., 2003).
    pub fn wand(&self, query: &[(TermId, f64)], k: usize) -> Check<SearchResult> {
        self.pruned(query, k, false)
    }

    /// Block-Max WAND with local bounds (Ding and Suel, 2011).
    pub fn block_max_wand(&self, query: &[(TermId, f64)], k: usize) -> Check<SearchResult> {
        self.pruned(query, k, true)
    }

    fn pruned(&self, query: &[(TermId, f64)], k: usize, use_blocks: bool) -> Check<SearchResult> {
        let query = canonical(query)?;
        let mut top = TopK::new(k);
        let mut stats = PruningStats::default();
        if k == 0 {
            return Ok(top.finish(stats));
        }
        // Keep the actual cursors in term order. Only sort a permutation.
        let mut cursors = Vec::new();
        for (term, weight) in query {
            if let Some(list) = self.posting_list(term) {
                stats.exhaustive_postings += list.postings.len();
                cursors.push(WeightedCursor {
                    cursor: list.cursor(),
                    doc_id: list.postings[0].doc_id,
                    weight,
                    upper: weight * list.term_max_impact,
                });
            }
        }
        let mut order: Vec<_> = (0..cursors.len()).collect();
        loop {
            order.retain(|&i| cursors[i].doc_id != DocId::MAX);
            if order.is_empty() {
                break;
            }
            order.sort_unstable_by_key(|&i| (cursors[i].doc_id, i));
            stats.pivot_iterations += 1;
            let Some(pivot_doc) = pivot(&cursors, &order, &top) else {
                for &i in &order {
                    cursors[i].seek(DocId::MAX, &mut stats);
                }
                break;
            };
            // Include every cursor tied at the pivot, even after the first
            // prefix that can beat the current worst result.
            let end = order
                .iter()
                .take_while(|&&i| cursors[i].doc_id <= pivot_doc)
                .count();
            let prefix = &order[..end];
            if use_blocks && top.heap.len() == k {
                let next_doc = order.get(end).map_or(DocId::MAX, |&i| cursors[i].doc_id);
                if let Some(target) = block_skip(&cursors, pivot_doc, next_doc, &top) {
                    let i = prefix
                        .iter()
                        .copied()
                        .max_by(|&a, &b| cursors[a].skip_priority(&cursors[b]))
                        .ok_or("missing pivot cursor")?;
                    cursors[i].seek(target, &mut stats);
                    stats.shallow_skips += 1;
                    continue;
                }
            }
            if cursors[order[0]].doc_id < pivot_doc {
                for &i in prefix {
                    if cursors[i].doc_id < pivot_doc {
                        cursors[i].seek(pivot_doc, &mut stats);
                    }
                }
                continue;
            }

            // All prefix IDs coincide, so the secondary sort key guarantees
            // the very same addition order as the exhaustive reference.
            let mut score = 0.;
            for &i in prefix {
                score += cursors[i].score_next()?;
            }
            stats.postings_examined += prefix.len();
            stats.docs_scored += 1;
            top.offer(pivot_doc, score)?;
        }
        Ok(top.finish(stats))
    }
}

struct WeightedCursor<'a> {
    cursor: PostingCursor<'a>,
    // Cache the head ID between seeks. MAX is outside the corpus.
    doc_id: DocId,
    weight: f64,
    upper: f64,
}

impl WeightedCursor<'_> {
    fn skip_priority(&self, other: &Self) -> Ordering {
        self.weight.total_cmp(&other.weight).then_with(|| {
            self.cursor
                .list
                .postings
                .len()
                .cmp(&other.cursor.list.postings.len())
        })
    }

    fn score_next(&mut self) -> Check<f64> {
        let posting = self.cursor.next().ok_or("exhausted pivot cursor")?;
        self.doc_id = self.cursor.current().map_or(DocId::MAX, |p| p.doc_id);
        Ok(self.weight * posting.impact)
    }

    fn seek(&mut self, target: DocId, stats: &mut PruningStats) {
        let list = self.cursor.list;
        let first_whole = self.cursor.position.div_ceil(list.block_size);
        self.doc_id = self
            .cursor
            .advance_to(target)
            .map_or(DocId::MAX, |p| p.doc_id);
        let after = if self.cursor.position == list.postings.len() {
            list.blocks.len()
        } else {
            self.cursor.position / list.block_size
        };
        stats.blocks_skipped += after.saturating_sub(first_whole);
    }
}

// For nonnegative inputs, replacing an impact by an upper bound is monotone
// in IEEE arithmetic *in the same addition order*. Search doc-ordered prefixes
// by binary search, folding their members in canonical order even for bounds.
// The threshold can only come from earlier documents, so once a prefix wins,
// all its supersets win. Infinite bounds are safe, actual scores must be finite.
fn pivot(cursors: &[WeightedCursor<'_>], order: &[usize], top: &TopK) -> Option<DocId> {
    // One or two contributions have no associativity ambiguity. Check these
    // common prefixes directly before binary searching the longer prefixes.
    let (short, order) = order.split_at(order.len().min(2));
    let mut upper = 0.;
    for &i in short {
        upper += cursors[i].upper;
        if top.competitive(cursors[i].doc_id, upper) {
            return Some(cursors[i].doc_id);
        }
    }
    let p = order.partition_point(|&i| {
        let doc = cursors[i].doc_id;
        let upper = cursors
            .iter()
            .enumerate()
            .filter(|(j, c)| (c.doc_id, *j) <= (doc, i))
            .fold(0., |sum, (_, c)| sum + c.upper);
        !top.competitive(doc, upper)
    });
    order.get(p).map(|&i| cursors[i].doc_id)
}

// Until another list joins or one of these blocks ends, no later document
// can have a higher bound or win a tie that the pivot would lose.
fn block_skip(
    cursors: &[WeightedCursor<'_>],
    pivot_doc: DocId,
    mut next_doc: DocId,
    top: &TopK,
) -> Option<DocId> {
    let mut upper = 0.;
    for c in cursors.iter().filter(|c| c.doc_id <= pivot_doc) {
        if let Some(block) = c.cursor.advance_block_to(pivot_doc) {
            upper += c.weight * block.block_max_impact;
            next_doc = next_doc.min(block.block_max_doc_id.saturating_add(1));
        }
    }
    (!top.competitive(pivot_doc, upper)).then_some(next_doc)
}

/// The temperature scales retrieval scores before softmax. Query likelihood
/// instead uses the original (unnormalized) query counts as log exponents.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FeedbackWeighting {
    QueryLikelihood,
    ScoreSoftmax { temperature: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rm3Config {
    pub feedback_docs: usize,
    pub expansion_terms: usize,
    pub mu: f64,
    /// Mass assigned to the truncated relevance model, in [0, 1].
    pub lambda: f64,
    pub weighting: FeedbackWeighting,
}

impl Default for Rm3Config {
    fn default() -> Self {
        Self {
            feedback_docs: 10,
            expansion_terms: 10,
            mu: 1000.,
            lambda: 0.5,
            weighting: FeedbackWeighting::QueryLikelihood,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rm3Result {
    /// Posterior probabilities in retrieval rank order.
    pub document_weights: Vec<(DocId, f64)>,
    /// Truncated and renormalized expansion model in descending probability order.
    pub rm1: SparseVector,
    /// Interpolated query in ascending term ID order.
    pub query: SparseVector,
}

#[derive(Debug, Clone, Default)]
struct TermCounts {
    frequencies: BTreeMap<TermId, u64>,
    length: u64,
}

impl TermCounts {
    fn add(&mut self, term: TermId, count: u64) -> Check<()> {
        self.length = self
            .length
            .checked_add(count)
            .ok_or("token count overflow")?;
        // Every term count is bounded by the checked total.
        if count > 0 {
            *self.frequencies.entry(term).or_default() += count;
        }
        Ok(())
    }

    fn frequency(&self, term: TermId) -> u64 {
        self.frequencies.get(&term).copied().unwrap_or_default()
    }

    fn denominator(&self, mu: f64) -> Check<f64> {
        if !mu.is_finite() || mu < 0. || (mu == 0. && self.length == 0) {
            return Err("expected finite nonnegative mu and positive smoothed length");
        }
        Ok(self.length as f64 + mu)
    }
}

/// Raw token counts for feedback, independent of learned impact weights.
/// Document offsets must agree with the retrieval index.
#[derive(Debug, Clone)]
pub struct LanguageModel {
    documents: Vec<TermCounts>,
    collection: TermCounts,
}

// Compensated addition avoids spurious simplex failures for large vocabularies.
fn probability_mass(values: &[(usize, f64)]) -> f64 {
    let (mut sum, mut correction) = (0., 0.);
    for &(_, weight) in values {
        let addend = weight - correction;
        let next = sum + addend;
        correction = (next - sum) - addend;
        sum = next;
    }
    sum
}

fn normalize_probabilities(values: &mut [(usize, f64)]) -> Check<()> {
    // Scale before summing so finite original query weights can span the
    // entire f64 range even when their unscaled total would overflow.
    let peak = values.iter().map(|&(_, w)| w).fold(0., f64::max);
    if peak == 0. || !peak.is_finite() {
        return Err("expected positive finite probability mass");
    }
    for (_, weight) in &mut *values {
        *weight /= peak;
    }
    let mass = probability_mass(values);
    for (_, weight) in values {
        *weight /= mass;
    }
    Ok(())
}

fn rank_weight(a: &(usize, f64), b: &(usize, f64)) -> Ordering {
    score_order(b.1, a.1).then(a.0.cmp(&b.0))
}

impl LanguageModel {
    /// Each document consists of (term ID, raw frequency) pairs. Repeated
    /// counts are combined, and the collection must contain at least one token.
    pub fn new(documents: &[Vec<(TermId, u64)>]) -> Check<Self> {
        let mut collection = TermCounts::default();
        let mut counts = Vec::with_capacity(documents.len());
        for document in documents {
            let mut row = TermCounts::default();
            for &(term, count) in document {
                row.add(term, count)?;
                collection.add(term, count)?;
            }
            counts.push(row);
        }
        if collection.length == 0 {
            return Err("empty token collection");
        }
        Ok(Self {
            documents: counts,
            collection,
        })
    }

    fn document(&self, doc_id: DocId) -> Check<&TermCounts> {
        self.documents
            .get(doc_id)
            .ok_or("unknown feedback document")
    }

    pub fn collection_length(&self) -> u64 {
        self.collection.length
    }

    pub fn collection_frequency(&self, term: TermId) -> u64 {
        self.collection.frequency(term)
    }

    pub fn document_length(&self, doc_id: DocId) -> Check<u64> {
        Ok(self.document(doc_id)?.length)
    }

    pub fn term_frequency(&self, doc_id: DocId, term: TermId) -> Check<u64> {
        Ok(self.document(doc_id)?.frequency(term))
    }

    pub fn collection_probability(&self, term: TermId) -> f64 {
        self.collection_frequency(term) as f64 / self.collection_length() as f64
    }

    /// Dirichlet P(term | document). With mu = 0 this is relative frequency
    /// and is undefined for an empty document.
    pub fn probability(&self, doc_id: DocId, term: TermId, mu: f64) -> Check<f64> {
        let doc = self.document(doc_id)?;
        let length = doc.denominator(mu)?;
        let prior = self.collection_probability(term);
        if doc.length == 0 {
            return Ok(prior);
        }
        Ok((doc.frequency(term) as f64 + mu * prior) / length)
    }

    fn feedback_posterior(
        &self,
        query: &[(TermId, f64)],
        hits: &[Hit],
        config: Rm3Config,
    ) -> Check<Vec<(DocId, f64)>> {
        let temperature = match config.weighting {
            FeedbackWeighting::QueryLikelihood => 1.,
            FeedbackWeighting::ScoreSoftmax { temperature } => temperature,
        };
        if !temperature.is_finite() || temperature <= 0. {
            return Err("expected positive finite temperature");
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut weights = Vec::new();
        for hit in hits {
            if !hit.score.is_finite() || !seen.insert(hit.doc_id) {
                return Err("expected distinct documents with finite scores");
            }
            self.document(hit.doc_id)?;
            weights.push((hit.doc_id, hit.score));
        }
        weights.sort_unstable_by(rank_weight);
        weights.truncate(config.feedback_docs);
        if config.weighting == FeedbackWeighting::QueryLikelihood {
            for (id, logit) in &mut weights {
                *logit = 0.;
                for &(term, weight) in query {
                    let p = self.probability(*id, term, config.mu)?;
                    // Positive smoothing can yield a probability smaller
                    // than the least representable positive f64.
                    let log_p = if p == 0. && config.mu > 0. {
                        config.mu.ln() + self.collection_probability(term).ln()
                            - self.document(*id)?.denominator(config.mu)?.ln()
                    } else {
                        p.ln()
                    };
                    *logit += weight * log_p;
                }
            }
        }
        // Subtract the log-sum-exp offset before temperature scaling so
        // even very large logits and very small temperatures remain usable.
        let peak = weights
            .iter()
            .map(|&(_, x)| x)
            .fold(f64::NEG_INFINITY, f64::max);
        if !peak.is_finite() {
            return Err("no feedback document has positive likelihood");
        }
        for (_, logit) in &mut weights {
            let delta = *logit - peak;
            let scaled = if delta.is_finite() {
                delta / temperature
            } else {
                *logit / temperature - peak / temperature
            };
            *logit = scaled.exp();
        }
        normalize_probabilities(&mut weights)?;
        Ok(weights)
    }

    /// Candidate terms are the union of the top feedback documents' vocabularies.
    /// The collection component includes every selected document, even those
    /// where a given candidate has zero count.
    pub fn rm3(
        &self,
        query: &[(TermId, f64)],
        hits: &[Hit],
        config: Rm3Config,
    ) -> Check<Rm3Result> {
        if config.feedback_docs == 0
            || config.expansion_terms == 0
            || !(0.0..=1.0).contains(&config.lambda)
        {
            return Err("expected positive feedback limits and lambda in [0, 1]");
        }
        let mut original = canonical(query)?;
        if original.is_empty() {
            return Err("empty feedback query");
        }
        let document_weights = self.feedback_posterior(&original, hits, config)?;
        normalize_probabilities(&mut original)?;

        // Factor the common background out of the marginal. This needs one
        // pass over the feedback tokens and one over the candidate terms.
        let mut background = 0.;
        let mut marginal = BTreeMap::<TermId, f64>::new();
        for &(id, posterior) in &document_weights {
            let doc = self.document(id)?;
            let length = doc.denominator(config.mu)?;
            background += posterior * (config.mu / length);
            for (&term, &tf) in &doc.frequencies {
                *marginal.entry(term).or_default() += posterior * (tf as f64 / length);
            }
        }
        let mut rm1: SparseVector = marginal
            .into_iter()
            .map(|(term, mass)| (term, mass + background * self.collection_probability(term)))
            .filter(|&(_, mass)| mass > 0.)
            .collect();
        rm1.sort_unstable_by(rank_weight);
        rm1.truncate(config.expansion_terms);
        normalize_probabilities(&mut rm1)?;

        let mut mixed: BTreeMap<_, _> = original
            .into_iter()
            .map(|(term, p)| (term, (1. - config.lambda) * p))
            .collect();
        for &(term, p) in &rm1 {
            *mixed.entry(term).or_default() += config.lambda * p;
        }
        let query: SparseVector = mixed.into_iter().filter(|&(_, p)| p > 0.).collect();
        let sum = probability_mass(&query);
        if !sum.is_finite() || (sum - 1.).abs() > 1e-12 {
            return Err("RM3 query failed probability normalization");
        }
        Ok(Rm3Result {
            document_weights,
            rm1,
            query,
        })
    }
}

/// Nonnegative weights on the query and the two feedback centroids.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RocchioConfig {
    pub alpha: f64,
    pub beta: f64,
    pub gamma: f64,
    /// Normalize after clamping and pruning. The zero vector stays empty.
    pub l2_normalize: bool,
    /// Cap new terms only. Original terms survive whenever their updated weight is positive.
    pub max_expansion_terms: Option<usize>,
}

impl Default for RocchioConfig {
    fn default() -> Self {
        Self {
            alpha: 1.,
            beta: 0.75,
            gamma: 0.15,
            l2_normalize: false,
            max_expansion_terms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RocchioResult {
    /// Updated sparse query in ascending term order.
    pub query: SparseVector,
    /// Weight removed by negative feedback, before pruning or L2 normalization.
    pub suppressed_terms: SparseVector,
    /// Subset of suppressed terms that lost their entire positive weight.
    pub clamped_terms: Vec<TermId>,
}

// Accumulate each centroid coordinate in units of its largest observation.
// Dividing each subnormal weight by the document count first could erase it,
// and summing large raw weights first could overflow.
#[derive(Default)]
struct CentroidTerm {
    peak: f64,
    scaled_sum: f64,
}

impl CentroidTerm {
    fn add(&mut self, weight: f64) {
        if weight > self.peak {
            self.scaled_sum *= self.peak / weight;
            self.peak = weight;
        }
        self.scaled_sum += weight / self.peak;
    }

    fn mean(self, count: usize) -> f64 {
        self.peak * (self.scaled_sum / count.max(1) as f64)
    }
}

/// Apply Rocchio with a zero centroid for an empty feedback set. Every document
/// in a nonempty set counts in the denominator, even when it lacks a term.
pub fn rocchio(
    query: &[(TermId, f64)],
    positive: &[SparseVector],
    negative: &[SparseVector],
    config: RocchioConfig,
) -> Check<RocchioResult> {
    if [config.alpha, config.beta, config.gamma]
        .iter()
        .any(|&x| !x.is_finite() || x < 0.)
    {
        return Err("invalid Rocchio coefficient");
    }
    let mut terms = BTreeMap::<TermId, (f64, [CentroidTerm; 2])>::new();
    for (term, weight) in canonical(query)? {
        terms.entry(term).or_default().0 = weight;
    }
    for (slot, docs) in [positive, negative].into_iter().enumerate() {
        for doc in docs {
            for (term, weight) in canonical(doc)? {
                terms.entry(term).or_default().1[slot].add(weight);
            }
        }
    }

    let mut query = Vec::new();
    let mut expansion = Vec::new();
    let mut suppressed_terms = Vec::new();
    let mut clamped_terms = Vec::new();
    for (term, (original, [pos, neg])) in terms {
        let before = config.alpha * original + config.beta * pos.mean(positive.len());
        let penalty = config.gamma * neg.mean(negative.len());
        if !before.is_finite() || !penalty.is_finite() {
            return Err("nonfinite Rocchio weight");
        }
        let weight = (before - penalty).max(0.);
        if weight < before {
            suppressed_terms.push((term, before - weight));
            if weight == 0. {
                clamped_terms.push(term);
            }
        }
        if weight > 0. {
            if original > 0. {
                query.push((term, weight));
            } else {
                expansion.push((term, weight));
            }
        }
    }
    if let Some(limit) = config.max_expansion_terms {
        expansion.sort_unstable_by(rank_weight);
        expansion.truncate(limit);
    }
    query.extend(expansion);
    query.sort_unstable_by_key(|&(term, _)| term);
    if config.l2_normalize && !query.is_empty() {
        // Scale first so squaring very large or very small weights is safe.
        let peak = query.iter().map(|&(_, w)| w).fold(0., f64::max);
        let norm = query
            .iter()
            .map(|&(_, w)| (w / peak).powi(2))
            .sum::<f64>()
            .sqrt();
        for (_, weight) in &mut query {
            *weight = (*weight / peak) / norm;
        }
        query.retain(|&(_, w)| w > 0.);
    }
    Ok(RocchioResult {
        query,
        suppressed_terms,
        clamped_terms,
    })
}

/// Seeded sparse vectors drawn from a discrete Zipf law with exponent one.
#[derive(Debug, Clone, PartialEq)]
pub struct ZipfWorkload {
    pub documents: Vec<SparseVector>,
    pub queries: Vec<SparseVector>,
}

// SplitMix64, using the high 53 bits of each draw for a uniform [0, 1).
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
    }

    fn term(&mut self, cdf: &[f64]) -> TermId {
        let sample = self.unit() * cdf[cdf.len() - 1];
        cdf.partition_point(|&x| x <= sample).min(cdf.len() - 1)
    }
}

impl ZipfWorkload {
    /// Max-pool repeated token activations per document, with a long tail of
    /// high impacts. Queries contain at least two distinct terms.
    pub fn generate(seed: u64, documents: usize, vocabulary: usize, queries: usize) -> Check<Self> {
        if vocabulary < 2 {
            return Err("multi-term workload requires at least two terms");
        }
        let mut rng = Rng(seed);
        let mut cdf = Vec::new();
        cdf.try_reserve_exact(vocabulary)
            .map_err(|_| "vocabulary too large")?;
        let mut sum = 0.;
        for rank in 1..=vocabulary {
            sum += 1. / rank as f64;
            cdf.push(sum);
        }
        let mut workload = Self {
            documents: Vec::new(),
            queries: Vec::new(),
        };
        workload
            .documents
            .try_reserve_exact(documents)
            .map_err(|_| "too many documents")?;
        workload
            .queries
            .try_reserve_exact(queries)
            .map_err(|_| "too many queries")?;
        for _ in 0..documents {
            let mut row = BTreeMap::<TermId, f64>::new();
            let tokens = 12 + (rng.unit() * 16.) as usize;
            for _ in 0..tokens {
                let term = rng.term(&cdf);
                let activation = 0.05 + 5. * rng.unit().powi(8);
                let impact = row.entry(term).or_default();
                *impact = impact.max(activation);
            }
            workload.documents.push(row.into_iter().collect());
        }
        for _ in 0..queries {
            let mut query = BTreeMap::new();
            let tokens = 3 + (rng.unit() * 6.) as usize;
            for _ in 0..tokens {
                *query.entry(rng.term(&cdf)).or_default() += 0.25 + rng.unit();
            }
            if query.len() == 1 {
                let other = usize::from(query.contains_key(&0));
                query.insert(other, 0.25 + rng.unit());
            }
            workload.queries.push(query.into_iter().collect());
        }
        Ok(workload)
    }
}

/// Counters are totals across queries. Ratios use the total posting counts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchmarkReport {
    pub queries: usize,
    pub exhaustive: PruningStats,
    pub wand: PruningStats,
    pub bmw: PruningStats,
}

impl PruningStats {
    fn accumulate(&mut self, other: Self) -> Check<()> {
        for (total, count) in [
            (&mut self.docs_scored, other.docs_scored),
            (&mut self.postings_examined, other.postings_examined),
            (&mut self.blocks_skipped, other.blocks_skipped),
            (&mut self.pivot_iterations, other.pivot_iterations),
            (&mut self.shallow_skips, other.shallow_skips),
            (&mut self.exhaustive_postings, other.exhaustive_postings),
        ] {
            *total = total.checked_add(count).ok_or("benchmark count overflow")?;
        }
        Ok(())
    }
}

impl BenchmarkReport {
    /// Check the average work inequalities and require actual posting and block
    /// pruning on a workload with sufficiently many matches.
    pub fn verify_pruning(&self) -> Check<()> {
        if self.bmw.docs_scored > self.wand.docs_scored
            || self.wand.docs_scored > self.exhaustive.docs_scored
            || self.bmw.postings_skipped == 0
            || self.bmw.blocks_skipped == 0
            || self.bmw.shallow_skips == 0
            || self.bmw.speedup_factor <= 1.
        {
            return Err("workload did not demonstrate block-max pruning");
        }
        Ok(())
    }
}

impl SparseIndex {
    /// Verify every rank, document ID and score bit against exhaustive search.
    /// Use [`BenchmarkReport::verify_pruning`] for workloads intended to prune.
    pub fn benchmark(&self, queries: &[SparseVector], k: usize) -> Check<BenchmarkReport> {
        let mut report = BenchmarkReport {
            queries: queries.len(),
            ..Default::default()
        };
        for query in queries {
            let reference = self.exhaustive(query, k)?;
            report.exhaustive.accumulate(reference.stats)?;
            for (result, stats) in [
                (self.wand(query, k)?, &mut report.wand),
                (self.block_max_wand(query, k)?, &mut report.bmw),
            ] {
                if reference.hits.len() != result.hits.len()
                    || reference.hits.iter().zip(&result.hits).any(|(a, b)| {
                        a.doc_id != b.doc_id || a.score.to_bits() != b.score.to_bits()
                    })
                {
                    return Err("top-k result differs from exhaustive search");
                }
                stats.accumulate(result.stats)?;
            }
        }
        for stats in [&mut report.exhaustive, &mut report.wand, &mut report.bmw] {
            stats.update_ratios();
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Check an independent, hand-computed ranking as well as work accounting.
    fn check_hits(
        index: &SparseIndex,
        query: &[(TermId, f64)],
        k: usize,
        expected: &[(DocId, f64)],
    ) -> Check<()> {
        let reference = index.exhaustive(query, k)?;
        let postings = reference.stats.exhaustive_postings;
        assert_eq!(reference.stats.postings_examined, postings);
        for result in [
            reference,
            index.wand(query, k)?,
            index.block_max_wand(query, k)?,
        ] {
            let hits: Vec<_> = result.hits.iter().map(|h| (h.doc_id, h.score)).collect();
            assert_eq!(hits, expected);
            let stats = result.stats;
            assert_eq!(stats.postings_skipped + stats.postings_examined, postings);
            assert!(stats.docs_scored <= stats.postings_examined);
            assert!((0. ..=1.).contains(&stats.skip_ratio));
            assert!(stats.speedup_factor.is_finite() && stats.speedup_factor >= 1.);
        }
        Ok(())
    }

    fn gapped_index(size: usize) -> Check<SparseIndex> {
        SparseIndex::with_block_size(
            &[
                vec![(1, 3.), (1, 1.)],
                vec![],
                vec![(1, 2.)],
                vec![(1, 0.)],
                vec![(1, 7.)],
                vec![(1, 1.)],
                vec![],
                vec![(1, 5.)],
            ],
            size,
        )
    }

    #[test]
    fn exact_metadata_includes_partial_final_block() -> Check<()> {
        let index = gapped_index(2)?;
        assert_eq!(index.doc_count(), 8);
        let list = index.posting_list(1).unwrap();
        let postings: Vec<_> = list
            .postings()
            .iter()
            .map(|p| (p.doc_id, p.impact))
            .collect();
        assert_eq!(postings, [(0, 4.), (2, 2.), (4, 7.), (5, 1.), (7, 5.)]);
        assert_eq!(list.term_max_impact(), 7.);
        let blocks: Vec<_> = list
            .blocks()
            .iter()
            .map(|b| (b.block_max_doc_id, b.block_max_impact))
            .collect();
        assert_eq!(blocks, [(2, 4.), (5, 7.), (7, 5.)]);
        assert!(index.posting_list(2).is_none());
        Ok(())
    }

    #[test]
    fn shallow_probe_never_consumes_postings() -> Check<()> {
        let index = gapped_index(2)?;
        let list = index.posting_list(1).unwrap();
        let mut cursor = list.cursor();
        for (target, block) in [(0, 0), (2, 0), (3, 1), (6, 2)] {
            assert_eq!(cursor.advance_block_to(target), Some(list.blocks()[block]));
        }
        assert_eq!(cursor.advance_block_to(8), None);
        assert_eq!(cursor.next(), Some(list.postings()[0]));
        assert_eq!(cursor.advance_to(4), Some(list.postings()[2]));
        assert_eq!(cursor.advance_block_to(0), Some(list.blocks()[1]));
        Ok(())
    }

    #[test]
    fn forward_seek_and_exhaustion_across_block_boundaries() -> Check<()> {
        for size in [1, 2, 3, 16, 64, usize::MAX] {
            let index = gapped_index(size)?;
            let list = index.posting_list(1).unwrap();
            let mut cursor = list.cursor();
            for target in 0..=8 {
                let expected = list.postings().iter().copied().find(|p| p.doc_id >= target);
                assert_eq!(cursor.advance_to(target), expected);
                assert_eq!(cursor.advance_to(0), expected);
            }
            assert_eq!(cursor.next(), None);
            assert_eq!(cursor.advance_block_to(0), None);
            assert_eq!(cursor.advance_to(usize::MAX), None);
        }
        Ok(())
    }

    #[test]
    fn default_block_size_and_zero_size_rejection() -> Check<()> {
        assert!(gapped_index(0).is_err());
        let index = SparseIndex::new(&vec![vec![(0, 1.)]; DEFAULT_BLOCK_SIZE + 1])?;
        assert_eq!(index.posting_list(0).unwrap().blocks().len(), 2);
        Ok(())
    }

    #[test]
    fn invalid_impacts_and_duplicate_overflow_are_rejected() {
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
            assert!(SparseIndex::new(&[vec![(1, invalid)]]).is_err());
        }
        assert!(SparseIndex::new(&[vec![(1, f64::MAX), (1, f64::MAX)]]).is_err());
    }

    #[test]
    fn invalid_query_entries_checked_even_when_unknown_or_k_zero() -> Check<()> {
        let index = gapped_index(1)?;
        for invalid in [f64::NAN, f64::INFINITY, -1.] {
            for k in [0, 3] {
                let q = [(1, 1.), (9, invalid)];
                assert!(index.exhaustive(&q, k).is_err());
                assert!(index.wand(&q, k).is_err());
                assert!(index.block_max_wand(&q, k).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn unbounded_sum_of_maxima_is_safe_but_score_overflow_errors() -> Check<()> {
        let index = SparseIndex::new(&[
            vec![(2, f64::MAX)],
            vec![(0, f64::MAX)],
            vec![(1, f64::MAX)],
        ])?;
        check_hits(&index, &[(0, 1.), (1, 1.), (2, 1.)], 1, &[(0, f64::MAX)])?;
        let index = SparseIndex::new(&[vec![(0, f64::MAX), (1, f64::MAX)]])?;
        for q in [
            vec![(0, 2.)],
            vec![(0, 1.), (1, 1.)],
            vec![(0, f64::MAX); 2],
        ] {
            assert!(index.exhaustive(&q, 1).is_err());
            assert!(index.wand(&q, 1).is_err());
            assert!(index.block_max_wand(&q, 1).is_err());
        }
        Ok(())
    }

    #[test]
    fn empty_corpus_or_query_and_no_matching_terms() -> Check<()> {
        check_hits(&SparseIndex::new(&[])?, &[(1, 1.)], 1, &[])?;
        let index = gapped_index(3)?;
        for query in [vec![], vec![(1, -0.), (0, 0.)], vec![(usize::MAX, 1.)]] {
            check_hits(&index, &query, 3, &[])?;
        }
        Ok(())
    }

    #[test]
    fn zero_k_does_no_work() -> Check<()> {
        let index = gapped_index(3)?;
        check_hits(&index, &[(1, 1.)], 0, &[])?;
        assert_eq!(
            index.block_max_wand(&[(1, 1.)], 0)?.stats.pivot_iterations,
            0
        );
        Ok(())
    }

    #[test]
    fn unlimited_k_returns_only_positive_weight_matches() -> Check<()> {
        check_hits(
            &gapped_index(2)?,
            &[(1, 0.5), (2, 100.)],
            usize::MAX,
            &[(4, 3.5), (7, 2.5), (0, 2.), (2, 1.), (5, 0.5)],
        )
    }

    #[test]
    fn duplicate_terms_merge_before_multiplication() -> Check<()> {
        let index = gapped_index(1)?;
        let query = [(1, 2.), (0, 1.), (1, 0.), (1, 0.5)];
        check_hits(&index, &query, 2, &[(4, 17.5), (7, 12.5)])?;
        assert_eq!(index.wand(&query, 2)?.stats.exhaustive_postings, 5);
        let big = 2_f64.powi(53);
        let ascending = [(1, 1.), (1, 1.), (1, big)];
        let descending = [(1, big), (1, 1.), (1, 1.)];
        assert_eq!(canonical(&descending)?, [(1, big + 2.)]);
        assert_eq!(index.wand(&ascending, 3)?, index.wand(&descending, 3)?);
        Ok(())
    }

    #[test]
    fn disjoint_lists_merge_with_exact_tie_breaks() -> Check<()> {
        let index = SparseIndex::with_block_size(
            &[
                vec![(2, 2.)],
                vec![(1, 1.)],
                vec![(3, 3.)],
                vec![(2, 3.)],
                vec![(1, 2.)],
            ],
            2,
        )?;
        check_hits(
            &index,
            &[(3, 1.), (1, 2.), (2, 1.)],
            4,
            &[(4, 4.), (2, 3.), (3, 3.), (0, 2.)],
        )
    }

    #[test]
    fn all_identical_scores_stop_at_first_k_ids() -> Check<()> {
        let index = SparseIndex::with_block_size(&vec![vec![(1, 1.), (2, 1.)]; 100], 3)?;
        let query = [(1, 1.), (2, 1.)];
        check_hits(&index, &query, 3, &[(0, 2.), (1, 2.), (2, 2.)])?;
        let stats = index.wand(&query, 3)?.stats;
        assert_eq!(stats.docs_scored, 3);
        assert_eq!(stats.postings_skipped, 194);
        assert_eq!(stats.blocks_skipped, 66);
        Ok(())
    }

    #[test]
    fn heap_accepts_earlier_id_on_equal_score_and_distinguishes_one_ulp() -> Check<()> {
        let mut top = TopK::new(1);
        top.offer(8, 1.)?;
        assert!(top.competitive(7, 1.));
        assert!(!top.competitive(9, 1.));
        top.offer(7, 1.)?;
        assert_eq!(top.finish(PruningStats::default()).hits[0].doc_id, 7);
        let index = SparseIndex::new(&[vec![(1, 1.)], vec![(1, 1_f64.next_up())]])?;
        check_hits(&index, &[(1, 1.)], 1, &[(1, 1_f64.next_up())])
    }

    #[test]
    fn canonical_global_and_local_bounds_do_not_round_away_a_winner() -> Check<()> {
        let big = 2_f64.powi(53);
        // Current doc order contributes big, 1, 1. That fold rounds down
        // twice and incorrectly ties document 0. Term order adds 1, 1, big.
        let docs = [
            vec![(3, big)],
            vec![(2, 1.)],
            vec![(2, big), (0, 1.), (1, 1.)],
        ];
        let query = [(2, 1.), (1, 1.), (3, 1.), (0, 1.)];
        for size in [1, 2, 3] {
            check_hits(
                &SparseIndex::with_block_size(&docs, size)?,
                &query,
                1,
                &[(2, big + 2.)],
            )?;
        }
        Ok(())
    }

    #[test]
    fn single_term_block_skips_count_only_whole_blocks() -> Check<()> {
        let docs = [9., 1., 2., 1., 10., 8., 7.].map(|impact| vec![(0, impact)]);
        let index = SparseIndex::with_block_size(&docs, 2)?;
        let query = [(0, 1.)];
        check_hits(&index, &query, 1, &[(4, 10.)])?;
        let stats = index.block_max_wand(&query, 1)?.stats;
        assert_eq!(stats.docs_scored, 2);
        assert_eq!(stats.postings_skipped, 5);
        assert_eq!(stats.blocks_skipped, 2);
        assert_eq!(stats.shallow_skips, 2);
        assert_eq!(stats.skip_ratio, 5. / 7.);
        assert_eq!(stats.speedup_factor, 3.5);
        Ok(())
    }

    #[test]
    fn block_skip_stops_at_next_cursor_and_includes_ties_at_pivot() -> Check<()> {
        let index = SparseIndex::with_block_size(
            &[
                vec![(0, 10.)],
                vec![(1, 1.)],
                vec![(1, 1.), (2, 10.)],
                vec![(1, 0.5)],
                vec![(1, 10.5)],
            ],
            3,
        )?;
        let q = [(0, 1.), (1, 1.), (2, 1.)];
        check_hits(&index, &q, 1, &[(2, 11.)])?;
        assert_eq!(index.block_max_wand(&q, 1)?.stats.shallow_skips, 1);
        Ok(())
    }

    #[test]
    fn block_skip_respects_earliest_prefix_block_end() -> Check<()> {
        let index = SparseIndex::with_block_size(
            &[
                vec![(0, 9.)],
                vec![(1, 1.), (2, 1.)],
                vec![(2, 1.)],
                vec![(1, 4.), (2, 8.)],
                vec![(1, 2.)],
            ],
            2,
        )?;
        let q = [(0, 1.), (1, 1.5), (2, 1.)];
        check_hits(&index, &q, 1, &[(3, 14.)])?;
        assert!(index.block_max_wand(&q, 1)?.stats.shallow_skips > 0);
        Ok(())
    }

    #[test]
    fn different_block_sizes_and_k_match_on_seeded_corpus() -> Check<()> {
        let workload = ZipfWorkload::generate(19, 151, 96, 35)?;
        for size in [1, 2, 3, 16, 64] {
            let index = SparseIndex::with_block_size(&workload.documents, size)?;
            for k in [1, 7, 160] {
                let report = index.benchmark(&workload.queries, k)?;
                assert!(report.bmw.docs_scored <= report.wand.docs_scored);
                assert!(report.wand.docs_scored <= report.exhaustive.docs_scored);
            }
        }
        Ok(())
    }

    #[test]
    fn seeded_workload_and_benchmark_repeat_exactly() -> Check<()> {
        let a = ZipfWorkload::generate(0, 96, 45, 28)?;
        let b = ZipfWorkload::generate(0, 96, 45, 28)?;
        assert_eq!(a, b);
        assert_ne!(a, ZipfWorkload::generate(1, 96, 45, 28)?);
        assert!(a.queries.iter().all(|q| q.len() >= 2));
        let run = |w: &ZipfWorkload| {
            SparseIndex::with_block_size(&w.documents, 2)?.benchmark(&w.queries, 4)
        };
        assert_eq!(run(&a)?, run(&b)?);
        Ok(())
    }

    #[test]
    fn degenerate_workload_does_not_claim_pruning() -> Check<()> {
        assert!(ZipfWorkload::generate(1, 3, 1, 2).is_err());
        let report = SparseIndex::new(&[])?.benchmark(&[], 3)?;
        assert_eq!(report.bmw.speedup_factor, 1.);
        assert!(report.verify_pruning().is_err());
        Ok(())
    }

    #[test]
    fn thousand_zipf_queries_match_bit_for_bit_and_prune() -> Check<()> {
        let workload = ZipfWorkload::generate(0x575a_ba11, 768, 384, 1_000)?;
        let index = SparseIndex::with_block_size(&workload.documents, 3)?;
        let report = index.benchmark(&workload.queries, 10)?;
        eprintln!("{report:#?}");
        assert_eq!(report.queries, 1_000);
        report.verify_pruning()?;
        assert!(report.bmw.postings_skipped > 0);
        assert!(report.bmw.blocks_skipped > 0);
        assert!(report.bmw.speedup_factor > 2.);
        assert!(report.bmw.docs_scored < report.wand.docs_scored);
        assert!(report.wand.docs_scored < report.exhaustive.docs_scored);
        Ok(())
    }

    #[test]
    fn rm3_handles_smallest_positive_smoothing_without_losing_support() -> Check<()> {
        let model = LanguageModel::new(&[vec![(0, 1)], vec![(1, 2)], vec![(2, 1)], vec![]])?;
        let mu = f64::from_bits(1);
        assert_eq!(model.probability(3, 2, mu)?, 0.25);
        let hits = [
            Hit {
                doc_id: 0,
                score: 2.,
            },
            Hit {
                doc_id: 1,
                score: 1.,
            },
        ];
        // Neither feedback document contains term 2. Its likelihood is
        // proportional to the reciprocal smoothed document length.
        let result = model.rm3(
            &[(2, 1.)],
            &hits,
            Rm3Config {
                mu,
                ..Default::default()
            },
        )?;
        check_distribution(&result.document_weights, &[(0, 2. / 3.), (1, 1. / 3.)]);
        Ok(())
    }

    #[test]
    fn rm3_original_weights_normalize_even_if_their_sum_overflows() -> Check<()> {
        let (model, hits, mut config) = rm3_fixture();
        config.weighting = FeedbackWeighting::ScoreSoftmax { temperature: 1. };
        config.lambda = 0.;
        let result = model.rm3(&[(1, f64::MAX), (2, f64::MAX)], &hits, config)?;
        assert_eq!(result.query, [(1, 0.5), (2, 0.5)]);
        Ok(())
    }

    #[test]
    fn rocchio_centroids_avoid_extreme_intermediate_overflow_and_underflow() -> Check<()> {
        let row = vec![(0, f64::MAX), (1, f64::from_bits(1))];
        let config = RocchioConfig {
            beta: 1.,
            ..Default::default()
        };
        let result = rocchio(&[], &vec![row.clone(); 3], &[], config)?;
        assert_eq!(result.query, row);
        Ok(())
    }

    #[test]
    fn feedback_queries_retrieve_an_initially_unmatched_document() -> Check<()> {
        let docs = [vec![(0, 1.), (1, 1.)], vec![(1, 8.)], vec![(2, 4.)]];
        let index = SparseIndex::with_block_size(&docs, 1)?;
        let model = LanguageModel::new(&[vec![(0, 1), (1, 1)], vec![(1, 1)], vec![(2, 1)]])?;
        let original = [(0, 1.)];
        let first = index.wand(&original, 3)?;
        assert_eq!(
            first.hits,
            [Hit {
                doc_id: 0,
                score: 1.
            }]
        );
        let rm3 = model.rm3(
            &original,
            &first.hits,
            Rm3Config {
                mu: 0.,
                ..Default::default()
            },
        )?;
        check_hits(&index, &rm3.query, 2, &[(1, 2.), (0, 1.)])?;
        let expanded = rocchio(&original, &docs[..1], &docs[2..], RocchioConfig::default())?;
        check_hits(&index, &expanded.query, 2, &[(1, 6.), (0, 2.5)])
    }

    fn rm3_fixture() -> (LanguageModel, [Hit; 2], Rm3Config) {
        let model = LanguageModel::new(&[vec![(0, 2), (1, 1)], vec![(0, 1), (2, 2)]]).unwrap();
        let hits = [
            Hit {
                doc_id: 1,
                score: 0.,
            },
            Hit {
                doc_id: 0,
                score: 2. * 3_f64.ln(),
            },
        ];
        (
            model,
            hits,
            Rm3Config {
                mu: 3.,
                ..Rm3Config::default()
            },
        )
    }

    fn check_distribution(actual: &[(usize, f64)], expected: &[(usize, f64)]) {
        assert_eq!(actual.len(), expected.len());
        for (&(id, p), &(target, value)) in actual.iter().zip(expected) {
            assert_eq!(id, target);
            assert!((p - value).abs() < 1e-12, "{p} != {value}");
        }
        let mass: f64 = actual.iter().map(|&(_, p)| p).sum();
        assert!((mass - 1.).abs() < 1e-12);
    }

    #[test]
    fn rm3_counts_merge_raw_frequencies() {
        let model =
            LanguageModel::new(&[vec![(5, 3), (2, 0), (5, 8)], vec![(5, 2), (1, 4)]]).unwrap();
        assert_eq!(model.collection_length(), 17);
        assert_eq!(model.collection_frequency(5), 13);
        assert_eq!(model.document_length(0), Ok(11));
        assert_eq!(model.term_frequency(0, 5), Ok(11));
        assert_eq!(model.term_frequency(0, 1), Ok(0));
        assert_eq!(model.collection_frequency(2), 0);
        assert!(model.document_length(2).is_err());
    }

    #[test]
    fn rm3_rejects_empty_or_overflowing_collection() {
        assert!(LanguageModel::new(&[]).is_err());
        assert!(LanguageModel::new(&[vec![(1, 0)]]).is_err());
        assert!(LanguageModel::new(&[vec![(1, u64::MAX)], vec![(2, 1)]]).is_err());
    }

    #[test]
    fn dirichlet_absent_term_and_unknown_term() {
        let (model, _, cfg) = rm3_fixture();
        assert_eq!(model.probability(0, 0, cfg.mu), Ok(7. / 12.));
        assert_eq!(model.probability(0, 2, cfg.mu), Ok(1. / 6.));
        assert_eq!(model.probability(0, 99, cfg.mu), Ok(0.));
    }

    #[test]
    fn dirichlet_smoothing_limits() {
        let (model, _, _) = rm3_fixture();
        assert_eq!(model.probability(0, 0, 0.), Ok(2. / 3.));
        assert!((model.probability(0, 0, 1e-14).unwrap() - 2. / 3.).abs() < 1e-12);
        assert!((model.probability(0, 0, 1e15).unwrap() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn dirichlet_empty_document_uses_collection_prior() {
        let model = LanguageModel::new(&[vec![], vec![(0, 3), (1, 1)]]).unwrap();
        assert_eq!(model.probability(0, 0, 10.), Ok(0.75));
        for mu in [0., -1., f64::NAN, f64::INFINITY] {
            assert!(model.probability(0, 0, mu).is_err());
        }
    }

    #[test]
    fn rm3_weighted_likelihood_preserves_query_multiplicity() {
        let (model, hits, cfg) = rm3_fixture();
        let result = model.rm3(&[(0, 1.), (0, 1.)], &hits, cfg).unwrap();
        // Likelihoods are (7/12)^2 and (5/12)^2.
        check_distribution(&result.document_weights, &[(0, 49. / 74.), (1, 25. / 74.)]);
    }

    #[test]
    fn rm3_normalizes_underflowing_likelihoods_in_log_space() {
        let (model, hits, cfg) = rm3_fixture();
        let result = model.rm3(&[(0, 10_000.)], &hits, cfg).unwrap();
        check_distribution(&result.document_weights, &[(0, 1.), (1, 0.)]);
    }

    #[test]
    fn rm3_unsmoothed_zero_likelihood_is_distinct_from_no_support() {
        let (model, hits, mut cfg) = rm3_fixture();
        cfg.mu = 0.;
        let result = model.rm3(&[(1, 1.)], &hits, cfg).unwrap();
        check_distribution(&result.document_weights, &[(0, 1.), (1, 0.)]);
        assert!(model.rm3(&[(1, 1.), (2, 1.)], &hits, cfg).is_err());
        assert!(model.rm3(&[(99, 1.)], &hits, cfg).is_err());
    }

    #[test]
    fn rm3_softmax_and_marginal_include_absent_term_smoothing() {
        let (model, hits, mut cfg) = rm3_fixture();
        cfg.weighting = FeedbackWeighting::ScoreSoftmax { temperature: 2. };
        let result = model.rm3(&[(0, 1.)], &hits, cfg).unwrap();
        check_distribution(&result.document_weights, &[(0, 0.75), (1, 0.25)]);
        check_distribution(&result.rm1, &[(0, 13. / 24.), (2, 1. / 4.), (1, 5. / 24.)]);
    }

    #[test]
    fn rm3_extreme_score_softmax_is_stable() {
        let (model, mut hits, mut cfg) = rm3_fixture();
        cfg.weighting = FeedbackWeighting::ScoreSoftmax {
            temperature: f64::MIN_POSITIVE,
        };
        hits[1].score = f64::MAX;
        let result = model.rm3(&[(0, 1.)], &hits, cfg).unwrap();
        check_distribution(&result.document_weights, &[(0, 1.), (1, 0.)]);
    }

    #[test]
    fn rm3_selects_top_docs_and_terms_breaking_ties_by_id() {
        let model = LanguageModel::new(&[vec![(4, 1), (2, 1), (3, 1)], vec![(1, 2)]]).unwrap();
        let (_, mut hits, mut cfg) = rm3_fixture();
        hits[1].score = 0.;
        cfg.feedback_docs = 1;
        cfg.expansion_terms = 2;
        let result = model.rm3(&[(4, 1.)], &hits, cfg).unwrap();
        check_distribution(&result.document_weights, &[(0, 1.)]);
        check_distribution(&result.rm1, &[(2, 0.5), (3, 0.5)]);
    }

    #[test]
    fn rm3_interpolation_endpoints_and_interior_conserve_mass() {
        let (model, hits, mut cfg) = rm3_fixture();
        cfg.feedback_docs = 1;
        cfg.mu = 0.;
        cfg.weighting = FeedbackWeighting::ScoreSoftmax { temperature: 1. };
        let original = [(9, 2.), (0, 1.), (0, 1.)];
        for (lambda, expected) in [
            (0., vec![(0, 0.5), (9, 0.5)]),
            (0.25, vec![(0, 13. / 24.), (1, 1. / 12.), (9, 3. / 8.)]),
            (1., vec![(0, 2. / 3.), (1, 1. / 3.)]),
        ] {
            cfg.lambda = lambda;
            let result = model.rm3(&original, &hits, cfg).unwrap();
            check_distribution(&result.query, &expected);
        }
    }

    #[test]
    fn rm3_lifts_relevant_cooccurrence_above_distractor() {
        let (model, hits, mut cfg) = rm3_fixture();
        cfg.mu = 0.1;
        let result = model.rm3(&[(1, 1.)], &hits, cfg).unwrap();
        let mixed: BTreeMap<_, _> = result.query.into_iter().collect();
        assert!(mixed[&0] > 0.25);
        assert!(mixed[&0] > mixed[&2]);
    }

    #[test]
    fn rm3_rejects_bad_query_hits_and_limits() {
        let (model, hits, cfg) = rm3_fixture();
        let q = [(0, 1.)];
        for w in [f64::NAN, -1., 0.] {
            assert!(model.rm3(&[(0, w)], &hits, cfg).is_err());
        }
        for bad in [
            vec![],
            vec![hits[0], hits[0]],
            vec![Hit {
                doc_id: 2,
                score: 0.,
            }],
            vec![Hit {
                doc_id: 0,
                score: f64::NAN,
            }],
        ] {
            assert!(model.rm3(&q, &bad, cfg).is_err());
        }
        for bad in [
            Rm3Config {
                expansion_terms: 0,
                ..cfg
            },
            Rm3Config {
                feedback_docs: 0,
                ..cfg
            },
            Rm3Config { lambda: 1.1, ..cfg },
            Rm3Config {
                lambda: f64::NAN,
                ..cfg
            },
            Rm3Config { mu: -1., ..cfg },
        ] {
            assert!(model.rm3(&q, &hits, bad).is_err());
        }
    }

    #[test]
    fn rm3_rejects_invalid_temperature() {
        let (model, hits, mut cfg) = rm3_fixture();
        for temperature in [0., -1., f64::NAN, f64::INFINITY] {
            cfg.weighting = FeedbackWeighting::ScoreSoftmax { temperature };
            assert!(model.rm3(&[(0, 1.)], &hits, cfg).is_err());
        }
    }

    #[test]
    fn rocchio_closed_form_with_both_centroids() -> Check<()> {
        let result = rocchio(
            &[(3, 2.), (1, 1.)],
            &[vec![(1, 2.), (2, 8.)], vec![(1, 6.), (3, 4.)]],
            &[vec![(1, 2.), (2, 4.)], vec![(1, 6.), (4, 4.)]],
            RocchioConfig {
                alpha: 2.,
                beta: 0.5,
                gamma: 0.25,
                ..Default::default()
            },
        )?;
        assert_eq!(result.query, [(1, 3.), (2, 1.5), (3, 5.)]);
        assert_eq!(result.suppressed_terms, [(1, 1.), (2, 0.5)]);
        assert!(result.clamped_terms.is_empty());
        Ok(())
    }

    #[test]
    fn rocchio_clamps_and_reports_actual_weight_removed() -> Check<()> {
        let result = rocchio(
            &[(1, 2.), (2, 1.)],
            &[],
            &[vec![(1, 2.), (2, 9.), (3, 1.)]],
            RocchioConfig {
                gamma: 1.,
                l2_normalize: true,
                ..Default::default()
            },
        )?;
        assert!(result.query.is_empty());
        assert_eq!(result.suppressed_terms, [(1, 2.), (2, 1.)]);
        assert_eq!(result.clamped_terms, [1, 2]);
        Ok(())
    }

    #[test]
    fn rocchio_no_feedback_scales_merged_query() -> Check<()> {
        let config = RocchioConfig {
            alpha: 0.5,
            ..Default::default()
        };
        let result = rocchio(&[(5, 2.), (2, 0.), (5, 4.)], &[], &[], config)?;
        assert_eq!(result.query, [(5, 3.)]);
        Ok(())
    }

    #[test]
    fn rocchio_centroid_counts_empty_documents() -> Check<()> {
        let result = rocchio(
            &[],
            &[vec![], vec![(7, 3.), (7, 5.)]],
            &[],
            RocchioConfig::default(),
        )?;
        assert_eq!(result.query, [(7, 3.)]);
        Ok(())
    }

    #[test]
    fn rocchio_new_term_cap_keeps_originals_and_prefers_lower_ids() -> Check<()> {
        let positive = [vec![(6, 8.), (5, 9.), (4, 8.)]];
        for (limit, expected) in [(0, vec![(9, 1.)]), (2, vec![(4, 8.), (5, 9.), (9, 1.)])] {
            let config = RocchioConfig {
                beta: 1.,
                max_expansion_terms: Some(limit),
                ..Default::default()
            };
            assert_eq!(rocchio(&[(9, 1.)], &positive, &[], config)?.query, expected);
        }
        Ok(())
    }

    #[test]
    fn rocchio_normalizes_after_pruning() -> Check<()> {
        let config = RocchioConfig {
            beta: 1.,
            l2_normalize: true,
            max_expansion_terms: Some(1),
            ..Default::default()
        };
        let result = rocchio(&[(2, 3.)], &[vec![(1, 4.), (3, 1.)]], &[], config)?;
        assert_eq!(result.query, [(1, 0.8), (2, 0.6)]);
        Ok(())
    }

    #[test]
    fn rocchio_l2_handles_extreme_finite_scales() -> Check<()> {
        let config = RocchioConfig {
            l2_normalize: true,
            ..Default::default()
        };
        for weight in [f64::MAX, f64::MIN_POSITIVE] {
            let result = rocchio(&[(3, weight), (4, weight)], &[], &[], config)?;
            assert_eq!(result.query.len(), 2);
            for (_, w) in result.query {
                assert!((w - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-15);
            }
        }
        Ok(())
    }

    #[test]
    fn rocchio_rejects_bad_coefficients_and_overflow() {
        let base = RocchioConfig::default();
        for config in [
            RocchioConfig {
                alpha: f64::NAN,
                ..base
            },
            RocchioConfig { beta: -1., ..base },
            RocchioConfig {
                gamma: f64::INFINITY,
                ..base
            },
            RocchioConfig { alpha: 2., ..base },
        ] {
            assert!(rocchio(&[(1, f64::MAX)], &[], &[], config).is_err());
        }
    }

    #[test]
    fn rocchio_validates_vectors_even_for_zero_coefficients() {
        let config = RocchioConfig {
            alpha: 0.,
            beta: 0.,
            gamma: 0.,
            ..Default::default()
        };
        assert!(rocchio(&[(1, -1.)], &[], &[], config).is_err());
        assert!(rocchio(&[], &[vec![(1, f64::NAN)]], &[], config).is_err());
        assert!(rocchio(&[], &[], &[vec![(1, f64::INFINITY)]], config).is_err());
    }
}
