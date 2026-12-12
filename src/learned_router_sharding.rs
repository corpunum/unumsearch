// SPDX-License-Identifier: Apache-2.0
//! Deterministic shard placement, selective search and scatter-gather latency.
//! Jump hash uses dense bucket numbers. Rendezvous and selective search use
//! stable shard IDs, with the smaller ID winning ties. Latency calculations
//! assume independent requests and a common time unit.
//!
//! * Place keys with [`jump_replicas`], [`Rendezvous`] or [`bounded_load_placement`].
//! * Build [`ShardSummary`] values and a [`ResourceRouter`] for lexical routing.
//!   Feed [`ResourceRouter::features`] into [`LinearRouter::rank`] for hybrid search.
//! * Use [`ScatterGather::verify_hedging`] to check the optimal delay against
//!   a seeded simulation for the chosen fan-out.

use crate::hybrid_rank_verify;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

type Check<T> = Result<T, &'static str>;
pub type ShardId = u64;

// SplitMix64 finalizer. Keep the stream increment separate from the permutation.
fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

// The midpoints of 2^52 equal intervals are all representable, including
// the last. Neither endpoint can reach a logarithm or an inverse CDF.
fn open_unit(bits: u64) -> f64 {
    ((bits >> 12) as f64 + 0.5) / (1_u64 << 52) as f64
}

/// Lamping–Veach jump consistent hash. Expected O(log n) time, constant space.
/// Only the new last bucket can acquire keys when the bucket count grows by one.
///
/// # Panics
/// Panics if there are no buckets.
pub fn jump_consistent_hash(mut key: u64, num_buckets: u32) -> u32 {
    assert!(num_buckets > 0, "jump hash needs at least one bucket");
    let mut bucket = 0_u64;
    loop {
        key = key.wrapping_mul(2862933555777941757).wrapping_add(1);
        // Exact floor of (bucket + 1) / U, U in (0, 1]. Even for u32::MAX
        // buckets the numerator fits in 63 bits and every jump advances.
        let next = ((bucket + 1) << 31) / ((key >> 33) + 1);
        if next >= u64::from(num_buckets) {
            return bucket as u32;
        }
        bucket = next;
    }
}

/// Place distinct copies, including the ordinary jump primary first. Each
/// subsequent virtual key draws from the remaining buckets via a sparse
/// Fisher–Yates shuffle. This takes exactly one jump hash per copy, even
/// at full replication. Only the primary has jump's scale-out guarantee.
pub fn jump_replicas(key: u64, num_buckets: u32, copies: u32) -> Check<Vec<u32>> {
    if num_buckets == 0 || copies > num_buckets {
        return Err("expected a nonempty pool and at most one copy per bucket");
    }
    let mut slots = BTreeMap::new();
    let mut placed = Vec::with_capacity(copies as usize);
    for i in 0..copies {
        let remaining = num_buckets - i;
        let virtual_key = key ^ mix64(u64::from(i));
        let slot = jump_consistent_hash(virtual_key, remaining);
        placed.push(slots.remove(&slot).unwrap_or(slot));
        let last = remaining - 1;
        if slot != last {
            let tail = slots.remove(&last).unwrap_or(last);
            slots.insert(slot, tail);
        }
    }
    Ok(placed)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Node {
    id: ShardId,
    salt: u64,
    weight: f64,
    log_weight: f64,
}

impl Node {
    fn cost(self, key: u64) -> f64 {
        // Independent exponential clocks with rates w win with probability
        // w / sum(w). Compare -ln(U) / w in log space to support even
        // subnormal weights without overflow or rounding the cost to zero.
        let u = open_unit(mix64(key ^ self.salt));
        (-u.ln()).ln() - self.log_weight
    }
}

/// Weighted highest-random-weight (rendezvous) routing. A zero weight
/// drains the shard. No score depends on the rest of the membership.
#[derive(Debug, Clone)]
pub struct Rendezvous {
    nodes: Vec<Node>,
}

impl Rendezvous {
    /// Build a routing snapshot from (stable shard ID, capacity) pairs.
    pub fn new(shards: &[(ShardId, f64)]) -> Check<Self> {
        let mut nodes = Vec::with_capacity(shards.len());
        let mut seen = BTreeSet::new();
        for &(id, weight) in shards {
            if !seen.insert(id) || !weight.is_finite() || weight < 0. {
                return Err("expected unique shard IDs and finite nonnegative weights");
            }
            if weight > 0. {
                nodes.push(Node {
                    id,
                    salt: mix64(id.wrapping_add(0x9e3779b97f4a7c15)),
                    weight,
                    log_weight: weight.ln(),
                });
            }
        }
        if nodes.is_empty() {
            return Err("expected at least one active shard");
        }
        nodes.sort_unstable_by_key(|node| node.id);
        Ok(Self { nodes })
    }

    /// O(n) time and constant space. Equal costs keep the first (lowest) ID.
    pub fn primary(&self, key: u64) -> ShardId {
        let mut best = self.nodes[0];
        let mut cost = best.cost(key);
        for &node in &self.nodes[1..] {
            let candidate = node.cost(key);
            if candidate < cost {
                best = node;
                cost = candidate;
            }
        }
        best.id
    }

    /// Return the first `copies` active shards in failover order.
    pub fn replicas(&self, key: u64, copies: usize) -> Check<Vec<ShardId>> {
        if copies > self.nodes.len() {
            return Err("more copies than active shards");
        }
        let mut ranks: Vec<_> = self.nodes.iter().map(|n| (n.cost(key), n.id)).collect();
        let order = |a: &(f64, ShardId), b: &(f64, ShardId)| {
            a.0.partial_cmp(&b.0).unwrap().then(a.1.cmp(&b.1))
        };
        if copies < ranks.len() {
            ranks.select_nth_unstable_by(copies, order);
            ranks.truncate(copies);
        }
        ranks.sort_unstable_by(order);
        Ok(ranks.into_iter().map(|(_, id)| id).collect())
    }

    /// Verify a single addition or drain with unchanged survivor capacities.
    /// The expected movement is the changed shard's capacity share in the
    /// larger pool (1/N for N equal shards). A finite sample can lie on
    /// either side of that expectation. Unrelated moves must always be zero.
    pub fn audit_change(&self, next: &Self, keys: &[u64]) -> Check<MovementAudit> {
        let (large, small) = if self.nodes.len() > next.nodes.len() {
            (&self.nodes, &next.nodes)
        } else {
            (&next.nodes, &self.nodes)
        };
        if keys.is_empty() || large.len() != small.len() + 1 {
            return Err("expected keys and exactly one addition or drain");
        }
        let i = large.iter().zip(small).take_while(|(a, b)| a == b).count();
        if large[i + 1..] != small[i..] {
            return Err("surviving shards must be unchanged");
        }
        let changed = large[i];
        let max_weight = large.iter().map(|n| n.weight).fold(0., f64::max);
        let total: f64 = large.iter().map(|n| n.weight / max_weight).sum();
        let mut moved = 0usize;
        let mut unrelated_moves = 0;
        for &key in keys {
            let a = self.primary(key);
            let b = next.primary(key);
            if a != b {
                moved += 1;
                if a != changed.id && b != changed.id {
                    unrelated_moves += 1;
                }
            }
        }
        Ok(MovementAudit {
            changed_shard: changed.id,
            expected_fraction: (changed.weight / max_weight) / total,
            moved_fraction: moved as f64 / keys.len() as f64,
            unrelated_moves,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MovementAudit {
    pub changed_shard: ShardId,
    pub expected_fraction: f64,
    pub moved_fraction: f64,
    pub unrelated_moves: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoadAudit {
    /// Pearson statistic against capacity-proportional expected counts.
    pub chi_squared: f64,
    /// Population standard deviation of raw counts divided by their mean.
    pub cv: f64,
    pub max_to_mean: f64,
}

/// Audit active shards in matching order. Use unit weights for uniform routing.
pub fn audit_load(loads: &[u64], weights: &[f64]) -> Check<LoadAudit> {
    if loads.len() != weights.len() || weights.iter().any(|w| !w.is_finite() || *w <= 0.) {
        return Err("expected one positive finite weight per active shard");
    }
    let total: f64 = loads.iter().map(|&n| n as f64).sum();
    if total == 0. {
        return Err("expected at least one assignment");
    }
    let max_weight = weights.iter().copied().fold(0., f64::max);
    let sum: f64 = weights.iter().map(|w| w / max_weight).sum();
    let mean = total / loads.len() as f64;
    let mut chi_squared = 0.;
    let mut variance = 0.;
    let mut peak = 0_u64;
    for (&load, &w) in loads.iter().zip(weights) {
        let expected = total * (w / max_weight) / sum;
        let count = load as f64;
        chi_squared += (count - expected).powi(2) / expected;
        variance += (count - mean).powi(2);
        peak = peak.max(load);
    }
    if !chi_squared.is_finite() {
        return Err("capacity ratio or statistic out of range");
    }
    Ok(LoadAudit {
        chi_squared,
        cv: (variance / loads.len() as f64).sqrt() / mean,
        max_to_mean: peak as f64 / mean,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedPlacement {
    /// One assignment per input, in input order.
    pub assignments: Vec<ShardId>,
    pub loads: BTreeMap<ShardId, usize>,
    pub capacity: usize,
}

/// Mirrokni–Thorup–Zadimoghaddam clockwise forwarding for a known batch of
/// unit requests on equal-capacity shards. Repeated keys are separate units.
/// Removing full nodes from the ring makes each lookup O(log n), even under
/// extreme skew. Input order determines which requests spill.
///
/// To enforce the real-valued bound strictly, round the cap down and reject
/// infeasible batches (for example, three units on two shards at epsilon=0).
pub fn bounded_load_placement(
    keys: &[u64],
    shards: &[ShardId],
    epsilon: f64,
) -> Check<BoundedPlacement> {
    if shards.is_empty() || !epsilon.is_finite() || epsilon < 0. {
        return Err("expected shards and finite nonnegative epsilon");
    }
    // Apply slack before dividing, so rounding an intermediate average
    // cannot turn an integral limit into the preceding integer.
    let count = keys.len() as f64;
    let capacity = (epsilon.mul_add(count, count) / shards.len() as f64).min(count) as usize;
    if capacity < keys.len().div_ceil(shards.len()) {
        return Err("no integral placement satisfies this capacity");
    }
    let mut loads = BTreeMap::new();
    let mut ring = BTreeSet::new();
    for &id in shards {
        if loads.insert(id, 0).is_some() {
            return Err("duplicate shard ID");
        }
        ring.insert((mix64(id.wrapping_add(0x9e3779b97f4a7c15)), id));
    }
    let mut assignments = Vec::with_capacity(keys.len());
    for &key in keys {
        // Total capacity is sufficient, so a successor exists until the
        // final assignment. Wrap at the end of the ring.
        let &node = ring
            .range((mix64(key), 0)..)
            .next()
            .or_else(|| ring.first())
            .unwrap();
        let load = loads.get_mut(&node.1).unwrap();
        *load += 1;
        assignments.push(node.1);
        if *load == capacity {
            ring.remove(&node);
        }
    }
    Ok(BoundedPlacement {
        assignments,
        loads,
        capacity,
    })
}

/// CORI statistics for one shard. Terms use the same normalization as the
/// centralized BM25 sample. The centroid and latency are optional inputs to
/// the hybrid model (a missing centroid or zero latency contributes zero).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ShardSummary {
    pub id: ShardId,
    pub doc_count: usize,
    /// Collection width (cw), including repeated tokens.
    pub word_count: usize,
    pub df: BTreeMap<String, usize>,
    pub centroid: Option<Vec<f32>>,
    pub latency_ms: f64,
}

impl ShardSummary {
    /// Stream documents into a sparse summary without retaining their bodies.
    pub fn from_documents(id: ShardId, docs: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let mut shard = Self {
            id,
            ..Self::default()
        };
        for body in docs {
            let tokens = hybrid_rank_verify::tokenize(body.as_ref());
            shard.doc_count += 1;
            shard.word_count += tokens.len();
            for term in tokens.into_iter().collect::<BTreeSet<_>>() {
                *shard.df.entry(term).or_default() += 1;
            }
        }
        shard
    }

    pub fn avg_doc_len(&self) -> f64 {
        self.word_count as f64 / self.doc_count.max(1) as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShardScore {
    pub shard: ShardId,
    pub score: f64,
}

fn rank_shards(mut scores: Vec<ShardScore>) -> Vec<ShardScore> {
    // All scores are finite. Treat signed zeros as equal.
    scores.sort_unstable_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap()
            .then(a.shard.cmp(&b.shard))
    });
    scores
}

/// Compact shard statistics plus one centrally scored ReDDE sample.
/// The sample, unlike the summaries, retains individual documents.
pub struct ResourceRouter {
    shards: BTreeMap<ShardId, ShardSummary>,
    cf: BTreeMap<String, usize>,
    avg_cw: f64,
    dimension: Option<usize>,
    sample: hybrid_rank_verify::Index,
    owners: Vec<ShardId>,
    sample_sizes: BTreeMap<ShardId, usize>,
}

fn check_embedding(v: &[f32], dimension: Option<usize>) -> Check<()> {
    if v.is_empty() || dimension.is_some_and(|d| d != v.len()) || v.iter().any(|x| !x.is_finite()) {
        return Err("expected finite vectors of the same nonzero dimension");
    }
    Ok(())
}

fn centroid_cosine(x: &[f32], y: &[f32]) -> f64 {
    let dot = |a: &[f32], b: &[f32]| {
        a.iter()
            .zip(b)
            .map(|(&u, &v)| f64::from(u) * f64::from(v))
            .sum::<f64>()
    };
    let norm = (dot(x, x) * dot(y, y)).sqrt();
    if norm == 0. {
        0.
    } else {
        (dot(x, y) / norm).clamp(-1., 1.)
    }
}

impl ResourceRouter {
    /// Supply representative samples without replacement as (shard, body).
    /// Unsampled shards contribute zero ReDDE evidence and still participate
    /// in CORI and centroid routing.
    pub fn new(summaries: Vec<ShardSummary>, samples: &[(ShardId, &str)]) -> Check<Self> {
        if summaries.is_empty() {
            return Err("expected at least one shard summary");
        }
        let mut shards = BTreeMap::new();
        let mut cf = BTreeMap::new();
        let mut dimension = None;
        for shard in summaries {
            if !shard.latency_ms.is_finite()
                || shard.latency_ms < 0.
                || (shard.doc_count == 0 && shard.word_count != 0)
                || (shard.df.is_empty() && shard.word_count != 0)
            {
                return Err("invalid latency or shard counts");
            }
            if let Some(v) = &shard.centroid {
                check_embedding(v, dimension)?;
                dimension = Some(v.len());
            }
            let mut remaining = shard.word_count;
            for (term, &df) in &shard.df {
                if term.is_empty() || df == 0 || df > shard.doc_count || df > remaining {
                    return Err("invalid document frequency");
                }
                remaining -= df;
                *cf.entry(term.clone()).or_default() += 1;
            }
            if shards.insert(shard.id, shard).is_some() {
                return Err("duplicate shard ID");
            }
        }
        let avg_cw =
            shards.values().map(|s| s.word_count as f64).sum::<f64>() / shards.len() as f64;
        let mut sample = hybrid_rank_verify::Index::default();
        let mut owners = Vec::with_capacity(samples.len());
        let mut sample_sizes = BTreeMap::new();
        for &(id, body) in samples {
            let shard = shards.get(&id).ok_or("unknown sample shard")?;
            let n = sample_sizes.entry(id).or_default();
            *n += 1;
            if *n > shard.doc_count {
                return Err("sample exceeds shard population");
            }
            sample.insert(owners.len() as u64, "", body)?;
            owners.push(id);
        }
        Ok(Self {
            shards,
            cf,
            avg_cw,
            dimension,
            sample,
            owners,
            sample_sizes,
        })
    }

    /// Number of shards containing a normalized term.
    pub fn collection_frequency(&self, term: &str) -> usize {
        self.cf.get(term).copied().unwrap_or_default()
    }

    /// Average CORI belief over query tokens. Missing terms contribute the
    /// 0.4 prior, including when every collection is empty.
    pub fn cori(&self, query: &str) -> Vec<ShardScore> {
        rank_shards(self.cori_scores(query))
    }

    fn cori_scores(&self, query: &str) -> Vec<ShardScore> {
        let n = self.shards.len() as f64;
        let terms = hybrid_rank_verify::tokenize(query);
        let mut scores: Vec<_> = self
            .shards
            .keys()
            .map(|&shard| ShardScore { shard, score: 0.4 })
            .collect();
        for term in &terms {
            let cf = self.collection_frequency(term);
            if cf == 0 {
                continue;
            }
            let i = ((n + 0.5) / cf as f64).ln() / n.ln_1p();
            for (row, shard) in scores.iter_mut().zip(self.shards.values()) {
                if let Some(&df) = shard.df.get(term) {
                    // A positive df implies avg_cw > 0.
                    let t = df as f64
                        / (df as f64 + 50. + 150. * shard.word_count as f64 / self.avg_cw);
                    row.score += 0.6 * t * i / terms.len() as f64;
                }
            }
        }
        scores
    }

    fn estimates(&self, query: &str, tau: f64) -> Check<BTreeMap<ShardId, f64>> {
        if !tau.is_finite() || tau < 0. {
            return Err("expected a finite nonnegative BM25 cutoff");
        }
        let mut counts = BTreeMap::new();
        for hit in self
            .sample
            .bm25(query, hybrid_rank_verify::Params::default())?
        {
            if hit.score <= tau {
                break;
            }
            *counts.entry(self.owners[hit.doc_id as usize]).or_default() += 1.;
        }
        for (&id, count) in &mut counts {
            *count = *count * self.shards[&id].doc_count as f64 / self.sample_sizes[&id] as f64;
        }
        Ok(counts)
    }

    /// ReDDE estimates of documents scoring strictly above tau on the
    /// centralized BM25 scale, extrapolated by N_s / N_sample_s.
    pub fn redde(&self, query: &str, tau: f64) -> Check<Vec<ShardScore>> {
        let estimates = self.estimates(query, tau)?;
        Ok(rank_shards(
            self.shards
                .keys()
                .map(|&shard| ShardScore {
                    shard,
                    score: estimates.get(&shard).copied().unwrap_or_default(),
                })
                .collect(),
        ))
    }

    /// Shortest descending prefix covering alpha of the estimated relevant
    /// mass. Zero mass needs no shards. This is a sample-based recall target.
    pub fn select_redde(&self, query: &str, tau: f64, alpha: f64) -> Check<Vec<ShardId>> {
        if !(0. ..=1.).contains(&alpha) {
            return Err("expected recall target in [0, 1]");
        }
        let mut ranked = self.redde(query, tau)?;
        ranked.retain(|r| r.score > 0.);
        let total = ranked.iter().map(|r| r.score).sum::<f64>();
        // Accumulate the smaller side of the budget. This avoids comparing
        // rounded products such as 0.8 * 6 against a mass of 24 / 5.
        let mut mass = 0.;
        if alpha <= 0.5 {
            let mut k = 0;
            while mass < alpha * total {
                mass += ranked[k].score;
                k += 1;
            }
            ranked.truncate(k);
        } else if alpha < 1. {
            while let Some(last) = ranked.last() {
                mass += last.score;
                if 1. - mass / total < alpha {
                    break;
                }
                ranked.pop();
            }
        }
        Ok(ranked.into_iter().map(|r| r.shard).collect())
    }

    /// Build model inputs once for scoring or calibration.
    pub fn features(
        &self,
        query: &str,
        tau: f64,
        vector: Option<&[f32]>,
    ) -> Check<BTreeMap<ShardId, ShardFeatures>> {
        if let Some(v) = vector {
            check_embedding(v, self.dimension)?;
        }
        let estimates = self.estimates(query, tau)?;
        Ok(self
            .cori_scores(query)
            .into_iter()
            .map(|row| {
                let shard = &self.shards[&row.shard];
                let cosine = vector
                    .zip(shard.centroid.as_deref())
                    .map_or(0., |(x, y)| centroid_cosine(x, y));
                (
                    row.shard,
                    ShardFeatures {
                        cori: row.score,
                        redde: estimates.get(&row.shard).copied().unwrap_or_default(),
                        cosine,
                        latency_ms: shard.latency_ms,
                    },
                )
            })
            .collect())
    }

    /// Compare top-k results using a common global scoring order. Supply the
    /// exhaustive ranking as distinct (document ID, shard ID) pairs. Filtering
    /// it exactly simulates restricting a shard-independent scoring function.
    /// Empty result sets have zero precision and recall.
    pub fn verify_selection(
        &self,
        ranked: &[(u64, ShardId)],
        selected: &[ShardId],
        k: usize,
    ) -> Check<SelectionAudit> {
        let mut routes = BTreeSet::new();
        for &id in selected {
            if !self.shards.contains_key(&id) || !routes.insert(id) {
                return Err("unknown or duplicate selected shard");
            }
        }
        let mut seen = BTreeSet::new();
        let mut retrieved = 0;
        let mut overlap = 0;
        for (i, &(doc, id)) in ranked.iter().enumerate() {
            if !self.shards.contains_key(&id) || !seen.insert(doc) {
                return Err("unknown shard or duplicate document in ranking");
            }
            if routes.contains(&id) && retrieved < k {
                retrieved += 1;
                overlap += usize::from(i < k);
            }
        }
        Ok(SelectionAudit {
            precision_at_k: overlap as f64 / retrieved.max(1) as f64,
            recall_at_k: overlap as f64 / ranked.len().min(k).max(1) as f64,
            shard_skip_ratio: (self.shards.len() - routes.len()) as f64 / self.shards.len() as f64,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionAudit {
    pub precision_at_k: f64,
    pub recall_at_k: f64,
    pub shard_skip_ratio: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ShardFeatures {
    pub cori: f64,
    pub redde: f64,
    pub cosine: f64,
    pub latency_ms: f64,
}

impl ShardFeatures {
    fn coordinates(self) -> [f64; 4] {
        [self.cori, self.redde, self.cosine, -self.latency_ms]
    }
}

/// Weights multiply CORI, estimated relevant count, cosine, and **negative**
/// latency in milliseconds. A positive fourth weight penalizes slow shards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LinearRouter {
    pub weights: [f64; 4],
}

impl LinearRouter {
    pub fn score(&self, x: ShardFeatures) -> Check<f64> {
        let score = self
            .weights
            .iter()
            .zip(x.coordinates())
            .map(|(w, v)| w * v)
            .sum::<f64>();
        score
            .is_finite()
            .then_some(score)
            .ok_or("non-finite routing score")
    }

    pub fn rank(&self, features: &BTreeMap<ShardId, ShardFeatures>) -> Check<Vec<ShardScore>> {
        let mut scores = Vec::with_capacity(features.len());
        for (&shard, &x) in features {
            scores.push(ShardScore {
                shard,
                score: self.score(x)?,
            });
        }
        Ok(rank_shards(scores))
    }

    /// Pairwise online perceptron. Update on a tie or inversion only.
    pub fn perceptron(
        &mut self,
        preferred: ShardFeatures,
        other: ShardFeatures,
        rate: f64,
    ) -> Check<bool> {
        if !rate.is_finite() || rate <= 0. {
            return Err("expected positive finite learning rate");
        }
        if self.score(preferred)? > self.score(other)? {
            return Ok(false);
        }
        let mut next = self.weights;
        for ((w, a), b) in next
            .iter_mut()
            .zip(preferred.coordinates())
            .zip(other.coordinates())
        {
            *w += rate * (a - b);
            if !w.is_finite() {
                return Err("perceptron weight overflow");
            }
        }
        self.weights = next;
        Ok(true)
    }

    /// Minimize `sum((w.x - y)^2) + lambda * ||w||^2`. Apply Givens rotations
    /// to the augmented system `[sqrt(lambda) I; X]` one observation at a time,
    /// avoiding the squared condition number of the normal equations.
    pub fn ridge(observations: &[(ShardFeatures, f64)], lambda: f64) -> Check<Self> {
        if !lambda.is_finite() || lambda <= 0. || observations.is_empty() {
            return Err("expected observations and positive finite regularization");
        }
        let mut qr = [[0.; 5]; 4];
        for (i, row) in qr.iter_mut().enumerate() {
            row[i] = lambda.sqrt();
        }
        for &(x, target) in observations {
            let [a, b, c, d] = x.coordinates();
            let mut obs = [a, b, c, d, target];
            if !obs.iter().all(|v| v.is_finite()) {
                return Err("non-finite ridge observation");
            }
            for (i, row) in qr.iter_mut().enumerate() {
                let r = row[i].hypot(obs[i]);
                if !r.is_finite() {
                    return Err("ridge factorization overflow");
                }
                let cos = row[i] / r;
                let sin = obs[i] / r;
                for (u, v) in row[i..].iter_mut().zip(&mut obs[i..]) {
                    (*u, *v) = (cos * *u + sin * *v, cos * *v - sin * *u);
                }
            }
        }
        let mut weights = [0.; 4];
        for (i, row) in qr.iter().enumerate().rev() {
            let tail = row
                .iter()
                .zip(weights)
                .skip(i + 1)
                .map(|(x, w)| x * w)
                .sum::<f64>();
            weights[i] = (row[4] - tail) / row[i];
            if !weights[i].is_finite() {
                return Err("non-finite ridge solution");
            }
        }
        Ok(Self { weights })
    }
}

/// A single shard's response time. All shards and delays use the same time unit.
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyDistribution(LatencyLaw);

#[derive(Debug, Clone, PartialEq)]
enum LatencyLaw {
    ShiftedLognormal { shift: f64, mu: f64, sigma: f64 },
    Pareto { scale: f64, shape: f64 },
    // Time and cumulative observation count, strictly increasing in both.
    Empirical(Vec<(f64, u64)>),
}

// Upper standard normal tail for z >= 0. Near the origin, integrate the
// density by the positive-term series for (Phi(z) - 1/2) / phi(z).
// Beyond 2, evaluate Laplace's continued fraction for Q(z) / phi(z)
// directly to avoid subtracting two nearly equal probabilities.
fn normal_tail(z: f64) -> f64 {
    let density = (-0.5 * z * z).exp() / std::f64::consts::TAU.sqrt();
    if z <= 2. {
        let mut term = z;
        let mut sum = term;
        for i in 1..=32 {
            term *= z * z / f64::from(2 * i + 1);
            sum += term;
            if term <= sum * f64::EPSILON {
                break;
            }
        }
        0.5 - density * sum
    } else {
        let mut tail = 0.;
        for i in (1..=100).rev() {
            tail = f64::from(i) / (z + tail);
        }
        density / (z + tail)
    }
}

impl LatencyDistribution {
    /// Time = shift + exp(mu + sigma * Z) for standard normal Z.
    pub fn shifted_lognormal(shift: f64, mu: f64, sigma: f64) -> Check<Self> {
        if shift < 0. || !shift.is_finite() || !mu.is_finite() || sigma <= 0. || !sigma.is_finite()
        {
            return Err("invalid lognormal parameters");
        }
        Ok(Self(LatencyLaw::ShiftedLognormal { shift, mu, sigma }))
    }

    /// Pareto type I with lower endpoint `scale` and tail exponent `shape`.
    pub fn pareto(scale: f64, shape: f64) -> Check<Self> {
        if scale <= 0. || !scale.is_finite() || shape <= 0. || !shape.is_finite() {
            return Err("invalid Pareto parameters");
        }
        Ok(Self(LatencyLaw::Pareto { scale, shape }))
    }

    /// Point masses specified as sorted (time, frequency) pairs. No
    /// interpolation between bins, including in the simulator.
    pub fn empirical(bins: &[(f64, u64)]) -> Check<Self> {
        if bins.is_empty() {
            return Err("empty latency histogram");
        }
        let mut cdf = Vec::with_capacity(bins.len());
        let mut previous = -1.;
        let mut total = 0u64;
        for &(time, count) in bins {
            if time < 0. || !time.is_finite() || time <= previous || count == 0 {
                return Err("invalid latency histogram");
            }
            total = total.checked_add(count).ok_or("histogram overflow")?;
            cdf.push((time, total));
            previous = time;
        }
        Ok(Self(LatencyLaw::Empirical(cdf)))
    }

    // Compute both tails so rare hedges remain measurable even when the
    // main CDF has rounded to 1.
    fn probabilities(&self, t: f64) -> (f64, f64) {
        match &self.0 {
            LatencyLaw::ShiftedLognormal { shift, mu, sigma } if t > *shift => {
                let z = ((t - shift).ln() - mu) / sigma;
                let q = normal_tail(z.abs());
                if z < 0. {
                    (q, 1. - q)
                } else {
                    (1. - q, q)
                }
            }
            LatencyLaw::Pareto { scale, shape } if t > *scale => {
                let ratio = t / scale;
                let log_ratio = if ratio.is_finite() {
                    ratio.ln()
                } else {
                    t.ln() - scale.ln()
                };
                let log_tail = -shape * log_ratio;
                (-log_tail.exp_m1(), log_tail.exp())
            }
            LatencyLaw::Empirical(bins) => {
                let end = bins.partition_point(|&(time, _)| time <= t);
                let count = if end == 0 { 0 } else { bins[end - 1].1 };
                let total = bins[bins.len() - 1].1;
                (
                    count as f64 / total as f64,
                    (total - count) as f64 / total as f64,
                )
            }
            _ => (0., 1.),
        }
    }

    // Sample the underlying law independently of the analytical CDF.
    fn sample(&self, unit: &mut impl FnMut() -> f64) -> f64 {
        match &self.0 {
            LatencyLaw::ShiftedLognormal { shift, mu, sigma } => {
                let z = (-2. * unit().ln()).sqrt() * (std::f64::consts::TAU * unit()).cos();
                shift + (mu + sigma * z).exp()
            }
            LatencyLaw::Pareto { scale, shape } => (scale.ln() - unit().ln() / shape).exp(),
            LatencyLaw::Empirical(bins) => {
                let target = unit() * bins[bins.len() - 1].1 as f64;
                bins[bins.partition_point(|&(_, count)| (count as f64) < target)].0
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TailLatency {
    pub p95: f64,
    pub p99: f64,
    pub p999: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HedgeReport {
    pub baseline: TailLatency,
    pub hedged: TailLatency,
    /// Expected backup launches per primary request.
    pub overhead: f64,
}

/// Paired predictions and observations at the optimal common delay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HedgeVerification {
    pub delay: f64,
    pub analytical: HedgeReport,
    pub simulated: HedgeReport,
    pub passed: bool,
}

impl HedgeReport {
    /// Absolute time saved at each percentile.
    pub fn reduction(&self) -> TailLatency {
        TailLatency {
            p95: self.baseline.p95 - self.hedged.p95,
            p99: self.baseline.p99 - self.hedged.p99,
            p999: self.baseline.p999 - self.hedged.p999,
        }
    }
}

// The bit patterns of nonnegative f64s have the same order as their
// values. Find the first feasible time, even at a point mass or across
// widely separated scales. The predicate must hold at positive infinity.
fn first_time(mut feasible: impl FnMut(f64) -> bool) -> f64 {
    let mut lo = 0;
    let mut hi = f64::INFINITY.to_bits();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if feasible(f64::from_bits(mid)) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    f64::from_bits(lo)
}

fn check_delay(delay: f64) -> Check<()> {
    if delay.is_nan() || delay < 0. {
        return Err("negative or NaN hedge delay");
    }
    Ok(())
}

/// An independent request to every shard, completed when all reply.
/// Each backup is an independent copy of its shard's primary. A common
/// nonnegative delay controls launch time. Positive infinity disables hedging.
#[derive(Debug, Clone, Copy)]
pub struct ScatterGather<'a>(&'a [LatencyDistribution]);

impl<'a> ScatterGather<'a> {
    pub fn new(shards: &'a [LatencyDistribution]) -> Check<Self> {
        if shards.is_empty() {
            return Err("expected at least one latency distribution");
        }
        Ok(Self(shards))
    }

    /// Product over shards of 1 - S_i(t) S_i(t - delay), with survival
    /// S_i(x) = P(L_i > x). The equivalent sum avoids cancellation near 0.
    pub fn cdf(&self, t: f64, delay: f64) -> Check<f64> {
        check_delay(delay)?;
        if t.is_nan() {
            return Err("NaN latency");
        }
        Ok(self.completion_cdf(t, delay))
    }

    fn completion_cdf(&self, t: f64, delay: f64) -> f64 {
        // Track the product and its complement separately. A very small
        // per-shard tail can be lost when rounding its CDF to one, yet
        // still matter at a percentile boundary or for a large fan-out.
        let mut complete = 1.;
        let mut late = 0.;
        for shard in self.0 {
            let (f, s) = shard.probabilities(t);
            let (backup_f, backup_s) = if t < delay || delay.is_infinite() {
                (0., 1.)
            } else {
                shard.probabilities(t - delay)
            };
            complete *= f + s * backup_f;
            late += (1. - late) * (s * backup_s);
        }
        if complete <= 0.5 {
            complete
        } else {
            1. - late
        }
    }

    /// Smallest nonnegative time with completion probability at least p.
    pub fn quantile(&self, p: f64, delay: f64) -> Check<f64> {
        check_delay(delay)?;
        if !(p > 0. && p < 1.) {
            return Err("expected an interior probability");
        }
        let t = first_time(|t| self.completion_cdf(t, delay) >= p);
        t.is_finite()
            .then_some(t)
            .ok_or("latency quantile overflow")
    }

    fn mean_survival(&self, delay: f64) -> f64 {
        // An online mean preserves a common value exactly. Rounding the
        // sum before dividing can move a feasible atom over budget.
        let mut mean = 0.;
        for (i, shard) in self.0.iter().enumerate() {
            mean += (shard.probabilities(delay).1 - mean) / (i + 1) as f64;
        }
        mean
    }

    /// Mean of P(primary > delay) over all shards. Completion at the delay
    /// wins a tie with the launch event.
    pub fn overhead(&self, delay: f64) -> Check<f64> {
        check_delay(delay)?;
        Ok(self.mean_survival(delay))
    }

    /// Minimize p99 subject to an expected backup budget per primary.
    /// For fixed draws, min(primary, delay + backup) is nondecreasing in
    /// delay. So is every quantile of their maximum, while overhead falls.
    /// Hence the first feasible delay is optimal, including on plateaus.
    pub fn optimal_hedge_delay(&self, beta: f64) -> Check<f64> {
        if !(0. ..=1.).contains(&beta) {
            return Err("invalid hedge budget");
        }
        if beta == 0.
            && self
                .0
                .iter()
                .any(|d| !matches!(d.0, LatencyLaw::Empirical(_)))
        {
            return Ok(f64::INFINITY);
        }
        Ok(first_time(|h| self.mean_survival(h) <= beta))
    }

    pub fn analyze(&self, delay: f64) -> Check<HedgeReport> {
        let tails = |h| -> Check<TailLatency> {
            Ok(TailLatency {
                p95: self.quantile(0.95, h)?,
                p99: self.quantile(0.99, h)?,
                p999: self.quantile(0.999, h)?,
            })
        };
        Ok(HedgeReport {
            overhead: self.overhead(delay)?,
            baseline: tails(f64::INFINITY)?,
            hedged: tails(delay)?,
        })
    }

    /// Solve for a delay and cross-check both baseline and hedged p95 and
    /// p99 against at least 10,000 paired trials. Tail error is relative
    /// to the prediction (a predicted zero requires an observed zero).
    /// Overhead error is absolute. Both reports also include p99.9, which
    /// has only ten expected exceedances at the minimum trial count.
    pub fn verify_hedging(
        &self,
        beta: f64,
        trials: usize,
        seed: u64,
        tail_tolerance: f64,
        overhead_tolerance: f64,
    ) -> Check<HedgeVerification> {
        if trials < 10_000
            || !tail_tolerance.is_finite()
            || tail_tolerance < 0.
            || !(0. ..=1.).contains(&overhead_tolerance)
        {
            return Err("invalid verification tolerance or fewer than 10000 trials");
        }
        let delay = self.optimal_hedge_delay(beta)?;
        let analytical = self.analyze(delay)?;
        let simulated = self.simulate(delay, trials, seed)?;
        let close = |a: TailLatency, b: TailLatency| {
            (a.p95 - b.p95).abs() <= tail_tolerance * a.p95
                && (a.p99 - b.p99).abs() <= tail_tolerance * a.p99
        };
        let passed = analytical.overhead <= beta
            && (analytical.overhead - simulated.overhead).abs() <= overhead_tolerance
            && close(analytical.baseline, simulated.baseline)
            && close(analytical.hedged, simulated.hedged);
        Ok(HedgeVerification {
            delay,
            analytical,
            simulated,
            passed,
        })
    }

    /// Paired discrete-event simulation. With independent service times
    /// and no queues the only events are the primary reply, optional
    /// launch and backup reply. Use the same draws across delay choices.
    pub fn simulate(&self, delay: f64, trials: usize, seed: u64) -> Check<HedgeReport> {
        check_delay(delay)?;
        if trials == 0 {
            return Err("expected at least one simulation trial");
        }
        let requests = trials
            .checked_mul(self.0.len())
            .ok_or("too many requests")?;
        let mut state = seed;
        let mut unit = || {
            state = state.wrapping_add(0x9e3779b97f4a7c15);
            open_unit(mix64(state))
        };
        let mut baseline = Vec::new();
        let mut hedged = Vec::new();
        for times in [&mut baseline, &mut hedged] {
            times
                .try_reserve_exact(trials)
                .map_err(|_| "too many trials")?;
        }
        let mut launches = 0usize;
        for _ in 0..trials {
            let mut plain: f64 = 0.;
            let mut tied: f64 = 0.;
            for shard in self.0 {
                let primary = shard.sample(&mut unit);
                let backup = shard.sample(&mut unit);
                plain = plain.max(primary);
                let reply = if primary > delay {
                    launches += 1;
                    primary.min(delay + backup)
                } else {
                    primary
                };
                tied = tied.max(reply);
            }
            if !plain.is_finite() {
                return Err("simulated latency overflow");
            }
            baseline.push(plain);
            hedged.push(tied);
        }
        let tails = |mut times: Vec<f64>| {
            times.sort_unstable_by(f64::total_cmp);
            // Nearest ranks ceil(n * (1 - 1/d)) = n - floor(n/d).
            TailLatency {
                p95: times[trials - trials / 20 - 1],
                p99: times[trials - trials / 100 - 1],
                p999: times[trials - trials / 1000 - 1],
            }
        };
        Ok(HedgeReport {
            baseline: tails(baseline),
            hedged: tails(hedged),
            overhead: launches as f64 / requests as f64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_reference_vectors_include_full_width_buckets() {
        for (key, thousand, full) in [
            (0, 0, 2_147_483_648),
            (1, 549, 3_094_789_146),
            (2, 338, 2_616_496_271),
            (0xdeadbeef, 285, 1_452_406_526),
            (u64::MAX, 313, 2_680_453_518),
        ] {
            assert_eq!(jump_consistent_hash(key, 1), 0);
            assert_eq!(jump_consistent_hash(key, 1000), thousand);
            assert_eq!(jump_consistent_hash(key, u32::MAX), full);
        }
    }

    #[test]
    #[should_panic(expected = "at least one bucket")]
    fn jump_has_no_valid_bucket_in_an_empty_pool() {
        jump_consistent_hash(42, 0);
    }

    #[test]
    fn jump_scale_out_only_moves_to_the_new_bucket() {
        for key in (0..4096).map(mix64) {
            let mut last = 0;
            for n in 2..=128 {
                let b = jump_consistent_hash(key, n);
                assert!(b == last || b == n - 1);
                last = b;
            }
        }
    }

    #[test]
    fn jump_uniformity_and_one_over_n_churn() -> Check<()> {
        let mut loads = [0; 16];
        let mut changed = 0;
        for key in (0..160_000).map(mix64) {
            let b = jump_consistent_hash(key, 16);
            loads[b as usize] += 1;
            changed += usize::from(b != jump_consistent_hash(key, 15));
        }
        let audit = audit_load(&loads, &[1.; 16])?;
        assert!(audit.chi_squared < 45. && audit.cv < 0.02 && audit.max_to_mean < 1.05);
        assert_eq!(changed as u64, loads[15]);
        assert!((changed as f64 / 160_000. - 1. / 16.).abs() < 0.003);
        Ok(())
    }

    #[test]
    fn jump_virtual_copies_are_distinct_stable_prefixes() -> Check<()> {
        for key in 0..128 {
            let all = jump_replicas(key, 17, 17)?;
            assert_eq!(all[0], jump_consistent_hash(key, 17));
            assert_eq!(jump_replicas(key, 17, 4)?, all[..4]);
            assert_eq!(all.into_iter().collect::<BTreeSet<_>>(), (0..17).collect());
        }
        assert!(jump_replicas(0, 1, 0)?.is_empty());
        assert!(jump_replicas(0, 1, 2).is_err());
        assert!(jump_replicas(0, 0, 0).is_err());
        Ok(())
    }

    #[test]
    fn jump_replica_positions_are_balanced() -> Check<()> {
        let mut histogram = [[0; 8]; 3];
        for key in (0..32_000).map(mix64) {
            for (row, bucket) in histogram.iter_mut().zip(jump_replicas(key, 8, 3)?) {
                row[bucket as usize] += 1;
            }
        }
        for row in histogram {
            assert!(audit_load(&row, &[1.; 8])?.chi_squared < 32.);
        }
        Ok(())
    }

    #[test]
    fn mixer_and_open_unit_have_reproducible_endpoints() {
        assert_eq!(mix64(0x9e3779b97f4a7c15), 0xe220a8397b1dcdaf);
        assert!(open_unit(0) > 0.);
        assert!(open_unit(u64::MAX) < 1.);
        assert_eq!(open_unit(0) + open_unit(u64::MAX), 1.);
    }

    #[test]
    fn rendezvous_loads_follow_capacity_proportions() -> Check<()> {
        let weights = [1., 2., 3., 4.];
        let router = Rendezvous::new(&[(0, 1.), (1, 2.), (2, 3.), (3, 4.)])?;
        let mut counts = [0; 4];
        for key in 0..100_000 {
            counts[router.primary(key) as usize] += 1;
        }
        assert!(audit_load(&counts, &weights)?.chi_squared < 22.);
        for (count, weight) in counts.into_iter().zip(weights) {
            assert!((count as f64 / 100_000. - weight / 10.).abs() < 0.006);
        }
        Ok(())
    }

    #[test]
    fn rendezvous_matches_exponential_race_across_weight_scales() -> Check<()> {
        let shards = [(99, 2.), (u64::MAX, 5.), (2, 1.)];
        let smallest = f64::from_bits(1);
        let tiny = Rendezvous::new(&shards.map(|(id, w)| (id, w * smallest)))?;
        let large = Rendezvous::new(&[(2, 1e307), (99, 2e307), (u64::MAX, 5e307)])?;
        for key in 0..4096 {
            let race = |&(id, w): &(u64, f64)| {
                let salt = mix64(id.wrapping_add(0x9e3779b97f4a7c15));
                -open_unit(mix64(key ^ salt)).ln() / w
            };
            let expected = shards
                .iter()
                .min_by(|a, b| race(a).total_cmp(&race(b)))
                .unwrap()
                .0;
            assert_eq!(tiny.primary(key), expected);
            assert_eq!(large.primary(key), expected);
        }
        Ok(())
    }

    #[test]
    fn rendezvous_replica_order_is_independent_of_input_order() -> Check<()> {
        let mut shards = [(26, 4.), (9, 8.), (1, 2.), (50, 1.)];
        let router = Rendezvous::new(&shards)?;
        shards.reverse();
        let other = Rendezvous::new(&shards)?;
        for key in 0..200 {
            let full = router.replicas(key, 4)?;
            assert_eq!(router.primary(key), full[0]);
            assert_eq!(full.iter().collect::<BTreeSet<_>>().len(), 4);
            for copies in 0..=4 {
                assert_eq!(other.replicas(key, copies)?, full[..copies]);
            }
        }
        Ok(())
    }

    #[test]
    fn rendezvous_drain_preserves_the_entire_surviving_order() -> Check<()> {
        let before = Rendezvous::new(&[(2, 1.), (4, 3.), (7, 2.), (8, 1.)])?;
        let after = Rendezvous::new(&[(2, 1.), (4, 0.), (7, 2.), (8, 1.)])?;
        for key in 0..4096 {
            let mut expected = before.replicas(key, 4)?;
            expected.retain(|&id| id != 4);
            assert_eq!(after.replicas(key, 3)?, expected);
            assert_eq!(after.primary(key), expected[0]);
        }
        assert!(after.replicas(42, 4).is_err());
        Ok(())
    }

    #[test]
    fn rendezvous_add_and_remove_only_move_the_new_share() -> Check<()> {
        let nodes: Vec<_> = (0..8).map(|id| (id, 1.)).collect();
        let small = Rendezvous::new(&nodes[..7])?;
        let large = Rendezvous::new(&nodes)?;
        let keys: Vec<_> = (0..60_000).collect();
        let audit = small.audit_change(&large, &keys)?;
        assert_eq!(audit, large.audit_change(&small, &keys)?);
        assert_eq!(audit.changed_shard, 7);
        assert_eq!(audit.unrelated_moves, 0);
        assert_eq!(audit.expected_fraction, 1. / 8.);
        assert!((audit.moved_fraction - audit.expected_fraction).abs() < 0.005);
        Ok(())
    }

    #[test]
    fn rendezvous_weighted_churn_uses_the_changed_capacity() -> Check<()> {
        let small = Rendezvous::new(&[(1, 1e308), (9, 5e307)])?;
        let large = Rendezvous::new(&[(1, 1e308), (5, 5e307), (9, 5e307)])?;
        let keys: Vec<_> = (0..50_000).map(mix64).collect();
        let audit = large.audit_change(&small, &keys)?;
        assert_eq!(audit.changed_shard, 5);
        assert_eq!(audit.unrelated_moves, 0);
        assert_eq!(audit.expected_fraction, 0.25);
        assert!((audit.moved_fraction - 0.25).abs() < 0.008);
        Ok(())
    }

    #[test]
    fn rendezvous_rejects_bad_membership_or_excess_copies() -> Check<()> {
        for w in [f64::NAN, f64::INFINITY, -0.5] {
            assert!(Rendezvous::new(&[(1, 1.), (2, w)]).is_err());
        }
        assert!(Rendezvous::new(&[(7, 0.), (7, 1.)]).is_err());
        assert!(Rendezvous::new(&[(7, 0.)]).is_err());
        assert!(Rendezvous::new(&[]).is_err());
        let only = Rendezvous::new(&[(0, 0.), (7, 0.5)])?;
        assert_eq!(only.primary(0), 7);
        assert!(only.replicas(10, usize::MAX).is_err());
        Ok(())
    }

    #[test]
    fn movement_audit_rejects_reweighting_and_multiple_changes() -> Check<()> {
        let old = Rendezvous::new(&[(1, 1.)])?;
        let next = Rendezvous::new(&[(0, 1.), (1, 1.)])?;
        let reweighted = Rendezvous::new(&[(0, 1.), (1, 2.)])?;
        let multiple = Rendezvous::new(&[(1, 1.), (2, 1.), (3, 1.)])?;
        assert!(old.audit_change(&old, &[0]).is_err());
        assert!(old.audit_change(&next, &[]).is_err());
        assert!(old.audit_change(&reweighted, &[0]).is_err());
        assert!(old.audit_change(&multiple, &[0]).is_err());
        Ok(())
    }

    #[test]
    fn load_audit_separates_raw_skew_and_capacity_fit() -> Check<()> {
        let raw = audit_load(&[1, 3], &[1., 1.])?;
        assert_eq!((raw.chi_squared, raw.cv, raw.max_to_mean), (1., 0.5, 1.5));
        assert_eq!(audit_load(&[1, 3], &[1., 3.])?.chi_squared, 0.);
        let extreme = audit_load(&[u64::MAX; 2], &[f64::MAX; 2])?;
        assert_eq!(
            (extreme.chi_squared, extreme.cv, extreme.max_to_mean),
            (0., 0., 1.)
        );
        Ok(())
    }

    #[test]
    fn load_audit_checks_shape_total_and_weight_domain() {
        assert!(audit_load(&[], &[]).is_err());
        assert!(audit_load(&[1, 2], &[1.]).is_err());
        assert!(audit_load(&[0, 0], &[1., 1.]).is_err());
        for w in [-1., 0., f64::NAN, f64::INFINITY] {
            assert!(audit_load(&[1], &[w]).is_err());
        }
    }

    #[test]
    fn bounded_placement_caps_a_single_hot_key() -> Check<()> {
        let shards: Vec<_> = (0..20).collect();
        let placement = bounded_load_placement(&[19; 10_000], &shards, 0.1)?;
        assert_eq!(placement.capacity, 550);
        assert_eq!(placement.assignments.len(), 10_000);
        assert_eq!(placement.loads.len(), shards.len());
        assert_eq!(placement.loads.values().sum::<usize>(), 10_000);
        assert_eq!(placement.loads.values().max(), Some(&550));
        for (id, count) in placement.loads {
            assert_eq!(
                count,
                placement.assignments.iter().filter(|&&s| s == id).count()
            );
        }
        Ok(())
    }

    #[test]
    fn bounded_placement_wraps_and_forwards_in_ring_order() -> Check<()> {
        // Ring order 1, 2, 0. The key hashes between 2 and 0.
        let result = bounded_load_placement(&[2; 6], &[0, 1, 2], 0.)?;
        assert_eq!(result.assignments, [0, 0, 1, 1, 2, 2]);
        assert_eq!(result, bounded_load_placement(&[2; 6], &[2, 0, 1], 0.)?);
        Ok(())
    }

    #[test]
    fn bounded_placement_enforces_the_real_limit_for_indivisible_loads() -> Check<()> {
        assert!(bounded_load_placement(&[1; 3], &[1, 2], 0.3).is_err());
        let uneven = bounded_load_placement(&[1; 3], &[1, 2], 0.4)?;
        assert_eq!(uneven.capacity, 2);
        // Compute 96 * (1 + 15/32) / 47 exactly at the boundary.
        let shards: Vec<_> = (0..47).collect();
        let boundary = bounded_load_placement(&[1; 96], &shards, 0.46875)?;
        assert_eq!(boundary.capacity, 3);
        Ok(())
    }

    #[test]
    fn bounded_placement_is_balanced_at_zero_slack() -> Check<()> {
        for n in 1..=24 {
            let keys: Vec<_> = (0..100 * n).map(mix64).collect();
            let shards: Vec<_> = (0..n).collect();
            let result = bounded_load_placement(&keys, &shards, 0.)?;
            assert!(result.loads.values().all(|&count| count == 100));
        }
        Ok(())
    }

    #[test]
    fn unsaturated_ring_only_moves_to_an_added_shard() -> Check<()> {
        let keys: Vec<_> = (0..2048).collect();
        let a = bounded_load_placement(&keys, &[3, 5, 7], 5.)?;
        let b = bounded_load_placement(&keys, &[3, 5, 7, 9], 5.)?;
        assert!(b.loads[&9] > 0);
        for (old, new) in a.assignments.iter().zip(b.assignments) {
            assert!(new == 9 || *old == new);
        }
        Ok(())
    }

    #[test]
    fn bounded_placement_handles_empty_batches_and_invalid_configuration() -> Check<()> {
        let empty = bounded_load_placement(&[], &[1, 2], 0.)?;
        assert!(empty.assignments.is_empty());
        assert_eq!(empty.loads, BTreeMap::from([(1, 0), (2, 0)]));
        assert!(bounded_load_placement(&[], &[], 1.).is_err());
        assert!(bounded_load_placement(&[1, 2], &[0, 0], 1.).is_err());
        for epsilon in [-1., f64::NAN, f64::INFINITY] {
            assert!(bounded_load_placement(&[1], &[0], epsilon).is_err());
        }
        Ok(())
    }

    #[test]
    fn summary_counts_distinct_terms_per_document_and_all_words() {
        let shard = ShardSummary::from_documents(17, ["FastFile fast", "fast_file", ""]);
        assert_eq!(shard.doc_count, 3);
        assert_eq!(shard.word_count, 5);
        assert_eq!(shard.avg_doc_len(), 5. / 3.);
        assert_eq!(
            shard.df,
            BTreeMap::from([("fast".into(), 2), ("file".into(), 2)])
        );
    }

    #[test]
    fn router_rejects_duplicate_shards_and_inconsistent_summaries() {
        let shard = ShardSummary::from_documents(2, ["a b"]);
        assert!(ResourceRouter::new(vec![], &[]).is_err());
        assert!(ResourceRouter::new(vec![shard.clone(), shard.clone()], &[]).is_err());
        for bad in [
            ShardSummary {
                doc_count: 0,
                ..shard.clone()
            },
            ShardSummary {
                word_count: 1,
                ..shard.clone()
            },
            ShardSummary {
                latency_ms: f64::NAN,
                ..shard
            },
        ] {
            assert!(ResourceRouter::new(vec![bad], &[]).is_err());
        }
    }

    #[test]
    fn cori_matches_closed_form_and_collection_frequency() {
        let router = ResourceRouter::new(
            vec![
                ShardSummary::from_documents(3, ["fox fox", "fox dog"]),
                ShardSummary::from_documents(1, ["dog dog"]),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(router.collection_frequency("fox"), 1);
        assert_eq!(router.collection_frequency("dog"), 2);
        assert_eq!(router.collection_frequency("absent"), 0);
        let ranked = router.cori("Fox");
        let t = 2. / (2. + 50. + 150. * 4. / 3.);
        let i = 2.5_f64.ln() / 3_f64.ln();
        assert_eq!(ranked[0].shard, 3);
        assert!((ranked[0].score - (0.4 + 0.6 * t * i)).abs() < 1e-14);
        assert_eq!(
            ranked[1],
            ShardScore {
                shard: 1,
                score: 0.4
            }
        );
    }

    #[test]
    fn cori_favors_narrower_shard_at_equal_df() {
        let router = ResourceRouter::new(
            vec![
                ShardSummary::from_documents(1, ["red blue blue blue"]),
                ShardSummary::from_documents(2, ["red"]),
            ],
            &[],
        )
        .unwrap();
        let ranked = router.cori("red");
        assert_eq!(ranked[0].shard, 2);
        assert!(ranked[0].score > ranked[1].score);
        let repeated = router.cori("red unknown red");
        let expected = (2. * ranked[0].score + 0.4) / 3.;
        assert!((repeated[0].score - expected).abs() < 1e-14);
    }

    #[test]
    fn cori_empty_collections_have_finite_prior_and_stable_ties() {
        let empty = ShardSummary::default();
        assert_eq!(empty.avg_doc_len(), 0.);
        let router = ResourceRouter::new(
            vec![
                ShardSummary {
                    id: 8,
                    ..empty.clone()
                },
                empty,
            ],
            &[],
        )
        .unwrap();
        for q in ["", "unknown"] {
            assert_eq!(
                router.cori(q),
                [
                    ShardScore {
                        shard: 0,
                        score: 0.4
                    },
                    ShardScore {
                        shard: 8,
                        score: 0.4
                    }
                ]
            );
        }
    }

    #[test]
    fn redde_rejects_unknown_samples_and_oversampling() {
        let shard = ShardSummary::from_documents(3, ["term"]);
        assert!(ResourceRouter::new(vec![shard.clone()], &[(4, "term")]).is_err());
        assert!(ResourceRouter::new(vec![shard], &[(3, "term"), (3, "term")]).is_err());
    }

    fn sampled_router() -> ResourceRouter {
        ResourceRouter::new(
            vec![
                ShardSummary::from_documents(1, ["x"; 3]),
                ShardSummary::from_documents(2, ["x", "y"].repeat(6)),
                ShardSummary::from_documents(3, ["x"; 40]),
            ],
            &[(1, "x"), (2, "y"), (1, "x"), (2, "x")],
        )
        .unwrap()
    }

    #[test]
    fn redde_extrapolates_each_sample_fraction_independently() {
        assert_eq!(
            sampled_router().redde("x", 0.).unwrap(),
            [
                ShardScore {
                    shard: 2,
                    score: 6.
                },
                ShardScore {
                    shard: 1,
                    score: 3.
                },
                ShardScore {
                    shard: 3,
                    score: 0.
                }
            ]
        );
    }

    #[test]
    fn redde_strict_cutoff_uses_global_sample_bm25() {
        let router = sampled_router();
        // df=3 among 4 sample documents of length 1. Saturation is exactly 1.
        let tau = (1.5_f64 / 3.5).ln_1p();
        assert_eq!(router.redde("x", tau).unwrap()[0].score, 0.);
        assert_eq!(router.redde("x", tau.next_down()).unwrap()[0].score, 6.);
    }

    #[test]
    fn redde_shortest_prefix_includes_boundary_and_skips_zero_mass() {
        let router = sampled_router();
        for (alpha, selected) in [
            (0., vec![]),
            (2. / 3., vec![2]),
            (0.67, vec![2, 1]),
            (1., vec![2, 1]),
        ] {
            assert_eq!(router.select_redde("x", 0., alpha).unwrap(), selected);
        }
        assert!(router.select_redde("missing", 0., 1.).unwrap().is_empty());
    }

    #[test]
    fn redde_fractional_mass_does_not_add_an_extra_shard_at_the_boundary() -> Check<()> {
        let summaries = vec![
            ShardSummary::from_documents(1, ["x", "x", "x", "x", "y", "y"]),
            ShardSummary::from_documents(2, ["x", "y", "y", "y", "y", "y"]),
        ];
        let mut sample = vec![(1, "x"); 4];
        sample.extend([(1, "y"), (2, "x")]);
        sample.extend([(2, "y"); 4]);
        let router = ResourceRouter::new(summaries, &sample)?;
        assert_eq!(router.select_redde("x", 0., 0.8)?, [1]);
        assert_eq!(router.select_redde("x", 0., 0.8_f64.next_up())?, [1, 2]);
        Ok(())
    }

    #[test]
    fn redde_rejects_invalid_budget_and_cutoff() {
        let router = sampled_router();
        for alpha in [-0.01, 1.01, f64::NAN] {
            assert!(router.select_redde("x", 0., alpha).is_err());
        }
        for tau in [-1., f64::INFINITY, f64::NAN] {
            assert!(router.redde("x", tau).is_err());
        }
    }

    #[test]
    fn centroid_cosines_handle_extremes_missing_and_zero_vectors() {
        let v = f32::MAX;
        let shards = [Some(vec![v, v]), Some(vec![0., 0.]), None]
            .into_iter()
            .enumerate()
            .map(|(i, centroid)| ShardSummary {
                id: i as u64,
                centroid,
                ..ShardSummary::default()
            })
            .collect();
        let router = ResourceRouter::new(shards, &[]).unwrap();
        let x = router.features("", 0., Some(&[-v, -v])).unwrap();
        assert!((x[&0].cosine + 1.).abs() < 1e-14);
        assert_eq!(x[&1].cosine, 0.);
        assert_eq!(x[&2].cosine, 0.);
        assert_eq!(router.features("", 0., None).unwrap()[&0].cosine, 0.);
    }

    #[test]
    fn centroid_dimensions_and_finiteness_checked_on_both_sides() {
        let shard = ShardSummary {
            centroid: Some(vec![1.]),
            ..ShardSummary::default()
        };
        let router = ResourceRouter::new(vec![shard.clone()], &[]).unwrap();
        for v in [vec![], vec![0., 1.], vec![f32::NAN]] {
            assert!(router.features("", 0., Some(&v)).is_err());
            let bad = ShardSummary {
                id: 1,
                centroid: Some(v),
                ..ShardSummary::default()
            };
            assert!(ResourceRouter::new(vec![bad, shard.clone()], &[]).is_err());
        }
    }

    #[test]
    fn hybrid_scores_all_features_and_penalizes_latency() {
        let model = LinearRouter {
            weights: [2., 3., 4., 0.5],
        };
        let x = ShardFeatures {
            cori: 0.5,
            redde: 2.,
            cosine: -0.5,
            latency_ms: 8.,
        };
        assert_eq!(model.score(x).unwrap(), 1.);
        let faster = ShardFeatures {
            latency_ms: 4.,
            ..x
        };
        let ranked = model
            .rank(&BTreeMap::from([(1, x), (3, faster), (2, faster)]))
            .unwrap();
        assert_eq!(
            ranked.iter().map(|r| r.shard).collect::<Vec<_>>(),
            [2, 3, 1]
        );
    }

    #[test]
    fn pairwise_perceptron_breaks_ties_then_stops_updating() {
        let x = ShardFeatures {
            cosine: 1.,
            latency_ms: 1.,
            ..ShardFeatures::default()
        };
        let y = ShardFeatures {
            cosine: -1.,
            latency_ms: 2.,
            ..x
        };
        let mut model = LinearRouter::default();
        assert!(model.perceptron(x, y, 0.25).unwrap());
        assert_eq!(model.weights, [0., 0., 0.5, 0.25]);
        assert!(model.score(x).unwrap() > model.score(y).unwrap());
        assert!(!model.perceptron(x, y, 0.25).unwrap());
        assert!(model.perceptron(y, x, 0.5).unwrap());
        assert!(model.score(y).unwrap() > model.score(x).unwrap());
    }

    #[test]
    fn perceptron_update_is_atomic_on_overflow() {
        let mut model = LinearRouter::default();
        let x = ShardFeatures {
            cori: 0.5,
            redde: 2.,
            ..ShardFeatures::default()
        };
        for rate in [0., -1., f64::NAN, f64::MAX] {
            assert!(model.perceptron(x, ShardFeatures::default(), rate).is_err());
            assert_eq!(model, LinearRouter::default());
        }
    }

    #[test]
    fn ridge_rank_deficient_features_have_closed_form_shrinkage() {
        let x = ShardFeatures {
            cori: 0.5,
            redde: 1.,
            cosine: 0.5,
            latency_ms: 1.,
        };
        // Two copies give w = 2*y*x / (lambda + 2*||x||^2).
        let model = LinearRouter::ridge(&[(x, 7.); 2], 2.).unwrap();
        for (w, expected) in model.weights.into_iter().zip([1., 2., 1., -2.]) {
            assert!((w - expected).abs() < 1e-13);
        }
    }

    #[test]
    fn ridge_solution_satisfies_regularized_normal_equations() {
        let observations = [
            (
                ShardFeatures {
                    cori: 0.4,
                    redde: 2.,
                    cosine: 0.5,
                    latency_ms: 0.1,
                },
                3.,
            ),
            (
                ShardFeatures {
                    cori: 0.7,
                    redde: 8.,
                    cosine: -1.,
                    latency_ms: 2.,
                },
                1.,
            ),
            (
                ShardFeatures {
                    cori: 0.6,
                    redde: 0.,
                    cosine: 1.,
                    latency_ms: 3.,
                },
                2.,
            ),
        ];
        let model = LinearRouter::ridge(&observations, 0.25).unwrap();
        for (j, weight) in model.weights.iter().enumerate() {
            let residual = observations
                .iter()
                .map(|&(x, y)| (model.score(x).unwrap() - y) * x.coordinates()[j])
                .sum::<f64>();
            assert!((residual + 0.25 * weight).abs() < 1e-12);
        }
    }

    #[test]
    fn ridge_rejects_missing_or_nonfinite_training_data() {
        let x = ShardFeatures::default();
        assert!(LinearRouter::ridge(&[], 1.).is_err());
        assert!(LinearRouter::ridge(&[(x, f64::NAN)], 1.).is_err());
        for lambda in [0., -1., f64::INFINITY] {
            assert!(LinearRouter::ridge(&[(x, 1.)], lambda).is_err());
        }
    }

    #[test]
    fn selection_audit_counts_hits_beyond_cutoff_as_false_positives() {
        let router = sampled_router();
        let hits = [(1, 1), (2, 2), (3, 3), (4, 1)];
        let report = router.verify_selection(&hits, &[1], 3).unwrap();
        assert_eq!(report.precision_at_k, 0.5);
        assert_eq!(report.recall_at_k, 1. / 3.);
        assert_eq!(report.shard_skip_ratio, 2. / 3.);
        assert_eq!(
            router
                .verify_selection(&hits, &[1, 2, 3], 8)
                .unwrap()
                .recall_at_k,
            1.
        );
    }

    #[test]
    fn selection_audit_zero_k_or_no_routes() {
        let router = sampled_router();
        for (routes, k) in [(vec![1, 2], 0), (vec![], 10)] {
            let audit = router.verify_selection(&[(1, 1)], &routes, k).unwrap();
            assert_eq!(audit.recall_at_k, 0.);
            assert_eq!(audit.precision_at_k, 0.);
        }
        assert_eq!(
            router
                .verify_selection(&[], &[], 10)
                .unwrap()
                .shard_skip_ratio,
            1.
        );
    }

    #[test]
    fn selection_audit_rejects_unknown_or_duplicate_ids_even_past_k() {
        let router = sampled_router();
        assert!(router.verify_selection(&[(1, 1), (1, 2)], &[1], 1).is_err());
        assert!(router.verify_selection(&[(1, 4)], &[1], 0).is_err());
        assert!(router.verify_selection(&[], &[1, 1], 1).is_err());
        assert!(router.verify_selection(&[], &[4], 1).is_err());
    }

    const TOPICS: [&str; 4] = ["music", "history", "science", "art"];

    fn topic_corpus() -> (ResourceRouter, hybrid_rank_verify::Index) {
        let mut full = hybrid_rank_verify::Index::default();
        let mut summaries = Vec::new();
        let mut samples = Vec::new();
        let bodies = TOPICS
            .iter()
            .enumerate()
            .map(|(i, term)| format!("{term} {}", "shared ".repeat(4 - i)))
            .collect::<Vec<_>>();
        for (i, body) in bodies.iter().enumerate() {
            let shard = i as u64;
            for j in 0..8 {
                full.insert(8 * shard + j, "", body).unwrap();
            }
            summaries.push(ShardSummary {
                centroid: Some(vec![1., i as f32]),
                latency_ms: 1. + i as f64,
                ..ShardSummary::from_documents(shard, [body; 8])
            });
            samples.extend([(shard, body.as_str()); 2]);
        }
        (ResourceRouter::new(summaries, &samples).unwrap(), full)
    }

    fn topic_oracle(full: &hybrid_rank_verify::Index, query: &str) -> Vec<(u64, ShardId)> {
        full.bm25(query, hybrid_rank_verify::Params::default())
            .unwrap()
            .into_iter()
            .map(|hit| (hit.doc_id, hit.doc_id / 8))
            .collect()
    }

    #[test]
    fn cori_one_shard_matches_exhaustive_bm25_across_topics() {
        let (router, full) = topic_corpus();
        for q in TOPICS {
            let oracle = topic_oracle(&full, q);
            let audit = router
                .verify_selection(&oracle, &[router.cori(q)[0].shard], 5)
                .unwrap();
            assert_eq!(audit.precision_at_k, 1.);
            assert_eq!(audit.recall_at_k, 1.);
            assert_eq!(audit.shard_skip_ratio, 0.75);
        }
    }

    #[test]
    fn redde_sample_matches_exhaustive_topic_counts_and_top_k() {
        let (router, full) = topic_corpus();
        for q in TOPICS {
            let oracle = topic_oracle(&full, q);
            assert_eq!(router.redde(q, 0.).unwrap()[0].score, oracle.len() as f64);
            let selected = router.select_redde(q, 0., 1.).unwrap();
            let audit = router.verify_selection(&oracle, &selected, 5).unwrap();
            assert_eq!(audit.precision_at_k, 1.);
            assert_eq!(audit.recall_at_k, 1.);
            assert_eq!(audit.shard_skip_ratio, 0.75);
        }
    }

    #[test]
    fn redde_mixed_topic_budget_tracks_exhaustive_recall() {
        let (router, full) = topic_corpus();
        let q = "music science";
        let oracle = topic_oracle(&full, q);
        assert_eq!(oracle.len(), 16);
        for alpha in [0.5, 1.] {
            let selected = router.select_redde(q, 0., alpha).unwrap();
            let audit = router.verify_selection(&oracle, &selected, 16).unwrap();
            assert_eq!(audit.precision_at_k, 1.);
            assert_eq!(audit.recall_at_k, alpha);
        }
    }

    #[test]
    fn perceptron_improves_held_out_topic_recall_at_fixed_cost() -> Check<()> {
        let (router, full) = topic_corpus();
        let train = router.features("art", 0., Some(&[1., 3.]))?;
        let held_out = router.features("science", 0., Some(&[1., 2.]))?;
        let oracle = topic_oracle(&full, "science");
        let evaluate = |model: LinearRouter| {
            let first = model.rank(&held_out)?[0].shard;
            router.verify_selection(&oracle, &[first], 5)
        };
        // Start with just a latency penalty, then learn from one useful
        // shard beating a faster but irrelevant one on a different query.
        let mut model = LinearRouter {
            weights: [0., 0., 0., 5.],
        };
        let before = evaluate(model)?;
        assert!(model.perceptron(train[&3], train[&0], 0.25)?);
        let after = evaluate(model)?;
        assert_eq!((before.recall_at_k, after.recall_at_k), (0., 1.));
        assert_eq!(before.shard_skip_ratio, after.shard_skip_ratio);
        assert_eq!(after.shard_skip_ratio, 0.75);
        Ok(())
    }

    #[test]
    fn hybrid_recall_cost_frontier_reaches_parity_at_half_fanout() {
        let (router, full) = topic_corpus();
        let oracle = topic_oracle(&full, "shared");
        let features = router.features("shared", 0., Some(&[1., 0.])).unwrap();
        let model = LinearRouter {
            weights: [1., 0.1, 1., 0.01],
        };
        let ranked = model.rank(&features).unwrap();
        let routes: Vec<_> = ranked.iter().map(|r| r.shard).collect();
        for (fanout, recall) in [0., 0.5, 1., 1., 1.].into_iter().enumerate() {
            let audit = router
                .verify_selection(&oracle, &routes[..fanout], 16)
                .unwrap();
            assert_eq!(audit.recall_at_k, recall);
            assert_eq!(audit.shard_skip_ratio, 1. - fanout as f64 / 4.);
        }
    }

    #[test]
    fn latency_distributions_reject_invalid_parameters() {
        for x in [-1., 0., f64::NAN, f64::INFINITY] {
            assert!(LatencyDistribution::pareto(1., x).is_err());
            assert!(LatencyDistribution::pareto(x, 2.).is_err());
            assert!(LatencyDistribution::shifted_lognormal(0., 1., x).is_err());
        }
        assert!(LatencyDistribution::shifted_lognormal(-1., 1., 1.).is_err());
        assert!(LatencyDistribution::shifted_lognormal(0., f64::INFINITY, 1.).is_err());
        assert!(ScatterGather::new(&[]).is_err());
    }

    #[test]
    fn latency_histogram_requires_ordered_finite_times_and_valid_counts() {
        assert!(LatencyDistribution::empirical(&[]).is_err());
        for first in [-1., 2., 3., f64::INFINITY, f64::NAN] {
            assert!(LatencyDistribution::empirical(&[(first, 1), (2., 1)]).is_err());
        }
        assert!(LatencyDistribution::empirical(&[(1., 0)]).is_err());
        assert!(LatencyDistribution::empirical(&[(1., u64::MAX), (2., 1)]).is_err());
    }

    #[test]
    fn lognormal_matches_standard_normal_central_and_tail_probabilities() -> Check<()> {
        let shards = [LatencyDistribution::shifted_lognormal(0., 0., 1.)?];
        let fan = ScatterGather::new(&shards)?;
        for (z, q) in [
            (0.0_f64, 0.5),
            (1., 0.15865525393145707),
            (2., 0.02275013194817921),
            (3., 0.0013498980316300945),
            (8., 6.220960574271784e-16),
        ] {
            assert!((fan.cdf((-z).exp(), f64::INFINITY)? / q - 1.).abs() < 3e-14);
            assert!((fan.overhead(z.exp())? / q - 1.).abs() < 3e-14);
        }
        Ok(())
    }

    #[test]
    fn shifted_lognormal_support_and_median() -> Check<()> {
        let shards = [LatencyDistribution::shifted_lognormal(3., 5f64.ln(), 0.5)?];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.cdf(3., 0.)?, 0.);
        assert_eq!(fan.cdf(8., f64::INFINITY)?, 0.5);
        assert!((fan.quantile(0.5, f64::INFINITY)? - 8.).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn pareto_support_and_rare_hedge_probability() -> Check<()> {
        let shards = [LatencyDistribution::pareto(2., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.cdf(2., 0.)?, 0.);
        assert_eq!(fan.cdf(4., f64::INFINITY)?, 0.75);
        assert!((fan.overhead(2e10)? / 1e-20 - 1.).abs() < 1e-14);
        Ok(())
    }

    #[test]
    fn empirical_cdf_is_right_continuous_with_left_inverse_quantiles() -> Check<()> {
        let shards = [LatencyDistribution::empirical(&[
            (0., 2),
            (3., 7),
            (20., 1),
        ])?];
        let fan = ScatterGather::new(&shards)?;
        let h = f64::INFINITY;
        assert_eq!(fan.cdf(-1., h)?, 0.);
        assert_eq!(fan.cdf(0., h)?, 0.2);
        assert_eq!(fan.cdf(3., h)?, 0.9);
        assert_eq!(fan.cdf(f64::INFINITY, h)?, 1.);
        assert_eq!(fan.quantile(0.2, h)?, 0.);
        assert_eq!(fan.quantile(0.9, h)?, 3.);
        assert_eq!(fan.quantile(0.90001, h)?, 20.);
        // (149 / 150) * (297 / 298) = 0.99 exactly.
        let pair = [
            LatencyDistribution::empirical(&[(1., 149), (100., 1)])?,
            LatencyDistribution::empirical(&[(1., 297), (100., 1)])?,
        ];
        assert_eq!(ScatterGather::new(&pair)?.quantile(0.99, h)?, 1.);
        Ok(())
    }

    #[test]
    fn scatter_gather_rejects_bad_times_probabilities_and_trials() -> Check<()> {
        let shards = [LatencyDistribution::pareto(1., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        assert!(fan.cdf(f64::NAN, 1.).is_err());
        assert!(fan.analyze(-1.).is_err());
        assert!(fan.simulate(f64::NAN, 1, 0).is_err());
        assert!(fan.simulate(1., 0, 0).is_err());
        assert!(fan.simulate(1., usize::MAX, 0).is_err());
        for p in [0., 1., f64::NAN] {
            assert!(fan.quantile(p, 0.).is_err());
        }
        for beta in [-0.01, 1.01, f64::NAN] {
            assert!(fan.optimal_hedge_delay(beta).is_err());
        }
        Ok(())
    }

    #[test]
    fn unrepresentable_latencies_report_overflow() -> Check<()> {
        let shards = [LatencyDistribution::shifted_lognormal(0., 1000., 1.)?];
        let fan = ScatterGather::new(&shards)?;
        assert!(fan.analyze(0.).is_err());
        assert!(fan.simulate(0., 1, 0).is_err());
        Ok(())
    }

    #[test]
    fn heterogeneous_scatter_gather_cdf_multiplies_independent_replies() -> Check<()> {
        let shards = [
            LatencyDistribution::pareto(2., 2.)?,
            LatencyDistribution::shifted_lognormal(3., 0., 1.)?,
            LatencyDistribution::empirical(&[(1., 3), (10., 2)])?,
        ];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.cdf(4., f64::INFINITY)?, 0.75 * 0.5 * 0.6);
        Ok(())
    }

    #[test]
    fn pareto_order_statistics_match_closed_form_for_32_shards() -> Check<()> {
        let shards = vec![LatencyDistribution::pareto(5., 3.)?; 32];
        let report = ScatterGather::new(&shards)?.analyze(0.)?;
        for (p, baseline, tied) in [
            (0.95_f64, report.baseline.p95, report.hedged.p95),
            (0.99, report.baseline.p99, report.hedged.p99),
            (0.999, report.baseline.p999, report.hedged.p999),
        ] {
            let survival = 1. - p.powf(1. / 32.);
            assert!((baseline - 5. / survival.cbrt()).abs() < baseline * 1e-10);
            assert!((tied - 5. / survival.powf(1. / 6.)).abs() < tied * 1e-10);
        }
        assert_eq!(report.overhead, 1.);
        Ok(())
    }

    #[test]
    fn delayed_hedge_cannot_help_before_backup_support() -> Check<()> {
        let shards = [LatencyDistribution::pareto(2., 1.)?];
        let fan = ScatterGather::new(&shards)?;
        for t in [3., 5., 6., 7.] {
            assert_eq!(fan.cdf(t, 5.)?, fan.cdf(t, f64::INFINITY)?);
        }
        assert!((fan.cdf(9., 5.)? - (1. - (2. / 9.) * (2. / 4.))).abs() < 1e-14);
        Ok(())
    }

    #[test]
    fn histogram_hedge_matches_exhaustive_event_enumeration() -> Check<()> {
        let shards = vec![LatencyDistribution::empirical(&[(0., 1), (2., 2), (9., 1)])?; 2];
        let fan = ScatterGather::new(&shards)?;
        let mut replies = Vec::new();
        let times = [0f64, 2., 2., 9.];
        for a in times {
            for b in times {
                replies.push(a.min(2. + b));
            }
        }
        assert_eq!(fan.overhead(2.)?, 0.25);
        for t in [0., 1., 2., 3., 4., 8., 9.] {
            let p = replies.iter().filter(|&&reply| reply <= t).count() as f64 / 16.;
            assert_eq!(fan.cdf(t, 2.)?, p * p);
        }
        Ok(())
    }

    #[test]
    fn primary_tied_with_launch_suppresses_backup() -> Check<()> {
        let shards = [LatencyDistribution::empirical(&[(5., 1)])?];
        let fan = ScatterGather::new(&shards)?;
        let report = fan.simulate(5., 10_000, 99)?;
        assert_eq!(report, fan.analyze(5.)?);
        assert_eq!(report.overhead, 0.);
        assert_eq!(report.baseline, report.hedged);
        Ok(())
    }

    #[test]
    fn hedge_budget_averages_distinct_primary_survivals() -> Check<()> {
        let shards = [
            LatencyDistribution::pareto(1., 2.)?,
            LatencyDistribution::empirical(&[(2., 1)])?,
        ];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.overhead(2.)?, 0.125);
        assert_eq!(fan.optimal_hedge_delay(0.125)?, 2.);
        Ok(())
    }

    #[test]
    fn pareto_optimal_delay_is_inverse_survival_and_budget_tight() -> Check<()> {
        let shards = [LatencyDistribution::pareto(1., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        for beta in [0.2_f64, 0.05, 0.01, 1e-20] {
            let h = fan.optimal_hedge_delay(beta)?;
            assert!((h * beta.sqrt() - 1.).abs() < 1e-14);
            assert!(fan.overhead(h)? <= beta);
            assert!(fan.overhead(h.next_down())? > beta);
        }
        Ok(())
    }

    #[test]
    fn discrete_budget_solver_returns_first_feasible_atom() -> Check<()> {
        let shards = [LatencyDistribution::empirical(&[
            (0., 80),
            (10., 18),
            (500., 2),
        ])?];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.optimal_hedge_delay(0.2)?, 0.);
        assert_eq!(fan.optimal_hedge_delay(0.02)?, 10.);
        assert_eq!(fan.optimal_hedge_delay(0.019)?, 500.);
        assert_eq!(fan.optimal_hedge_delay(0.)?, 500.);
        let identical = vec![LatencyDistribution::empirical(&[(1., 95), (100., 5)])?; 3];
        assert_eq!(
            ScatterGather::new(&identical)?.optimal_hedge_delay(0.05)?,
            1.
        );
        Ok(())
    }

    #[test]
    fn zero_budget_disables_hedges_for_unbounded_support() -> Check<()> {
        let shards = [LatencyDistribution::pareto(1., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        assert_eq!(fan.optimal_hedge_delay(1.)?, 0.);
        let h = fan.optimal_hedge_delay(0.)?;
        assert_eq!(h, f64::INFINITY);
        let report = fan.analyze(h)?;
        assert_eq!(report.baseline, report.hedged);
        assert_eq!(report.overhead, 0.);
        Ok(())
    }

    #[test]
    fn increasing_budget_improves_all_three_tails() -> Check<()> {
        let shards = vec![LatencyDistribution::shifted_lognormal(2., 1., 0.8)?; 8];
        let fan = ScatterGather::new(&shards)?;
        let mut last = fan.analyze(f64::INFINITY)?.reduction();
        for beta in [0.01, 0.05, 0.1, 0.25] {
            let report = fan.analyze(fan.optimal_hedge_delay(beta)?)?;
            let savings = report.reduction();
            assert!(report.overhead <= beta);
            assert!(savings.p95 > last.p95 && savings.p99 > last.p99 && savings.p999 > last.p999);
            last = savings;
        }
        Ok(())
    }

    #[test]
    fn mixed_solver_p99_beats_every_feasible_grid_delay() -> Check<()> {
        let shards = [
            LatencyDistribution::pareto(1., 1.5)?,
            LatencyDistribution::empirical(&[(1., 9), (50., 1)])?,
            LatencyDistribution::shifted_lognormal(1., 0., 0.5)?,
        ];
        let fan = ScatterGather::new(&shards)?;
        let best = fan.optimal_hedge_delay(0.1)?;
        let optimal_p99 = fan.quantile(0.99, best)?;
        for delay in 0..=50 {
            let h = f64::from(delay);
            if fan.overhead(h)? <= 0.1 {
                assert!(fan.quantile(0.99, h)? >= optimal_p99);
            } else {
                assert!(h < best);
            }
        }
        Ok(())
    }

    #[test]
    fn seeded_simulation_pairs_primaries_across_delays() -> Check<()> {
        let shards = [LatencyDistribution::pareto(1., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        let first = fan.simulate(0., 10_000, 7)?;
        assert_eq!(first, fan.simulate(0., 10_000, 7)?);
        let disabled = fan.simulate(f64::INFINITY, 10_000, 7)?;
        assert_eq!(first.baseline, disabled.baseline);
        assert_eq!(disabled.baseline, disabled.hedged);
        assert_eq!(disabled.overhead, 0.);
        assert_eq!(first.overhead, 1.);
        Ok(())
    }

    #[test]
    fn hedge_verification_checks_its_gate_and_can_report_a_miss() -> Check<()> {
        let shards = [LatencyDistribution::pareto(1., 2.)?];
        let fan = ScatterGather::new(&shards)?;
        assert!(fan.verify_hedging(0.1, 9999, 0, 0.1, 0.1).is_err());
        for bad in [-0.1, f64::INFINITY, f64::NAN] {
            assert!(fan.verify_hedging(0.1, 10_000, 0, bad, 0.1).is_err());
            assert!(fan.verify_hedging(0.1, 10_000, 0, 0.1, bad).is_err());
        }
        let strict = fan.verify_hedging(0.1, 10_000, 0, 0., 0.)?;
        assert!(!strict.passed);
        assert_eq!(strict.delay, fan.optimal_hedge_delay(0.1)?);
        assert_eq!(strict.analytical, fan.analyze(strict.delay)?);
        Ok(())
    }

    fn check_simulated_tails(shards: &[LatencyDistribution], beta: f64) -> Check<()> {
        let fan = ScatterGather::new(shards)?;
        let comparison = fan.verify_hedging(beta, 120_000, 431, 0.025, 0.002)?;
        assert!(comparison.passed, "{comparison:?}");
        let exact = comparison.analytical;
        let sample = comparison.simulated;
        assert!(exact.overhead <= beta);
        assert!((exact.overhead - sample.overhead).abs() < 0.002);
        for (a, b) in [
            (exact.baseline, sample.baseline),
            (exact.hedged, sample.hedged),
        ] {
            assert!((a.p95 / b.p95 - 1.).abs() < 0.012, "{a:?} {b:?}");
            assert!((a.p99 / b.p99 - 1.).abs() < 0.025, "{a:?} {b:?}");
            assert!((a.p999 / b.p999 - 1.).abs() < 0.06, "{a:?} {b:?}");
        }
        Ok(())
    }

    #[test]
    fn pareto_hedges_match_simulation_at_shard_p95() -> Check<()> {
        check_simulated_tails(&vec![LatencyDistribution::pareto(3., 4.)?; 6], 0.05)
    }

    #[test]
    fn shifted_lognormal_hedges_match_simulation() -> Check<()> {
        check_simulated_tails(
            &vec![LatencyDistribution::shifted_lognormal(1., 2., 0.45)?; 5],
            0.08,
        )
    }

    #[test]
    fn mixed_hedges_match_simulation() -> Check<()> {
        check_simulated_tails(
            &[
                LatencyDistribution::empirical(&[(1., 8), (3., 2)])?,
                LatencyDistribution::shifted_lognormal(1., 0.9, 0.42)?,
                LatencyDistribution::pareto(3., 5.)?,
            ],
            0.05,
        )
    }

    #[test]
    fn empirical_hedges_match_discrete_simulation() -> Check<()> {
        let shards = vec![LatencyDistribution::empirical(&[(2., 92), (10., 6), (100., 2)])?; 3];
        let fan = ScatterGather::new(&shards)?;
        let exact = fan.analyze(2.)?;
        let sample = fan.simulate(2., 50_000, 992)?;
        assert!((sample.overhead - exact.overhead).abs() < 0.002);
        assert_eq!(sample.baseline.p95, exact.baseline.p95);
        assert_eq!(sample.baseline.p99, exact.baseline.p99);
        assert_eq!(sample.hedged.p95, exact.hedged.p95);
        assert_eq!(sample.hedged.p99, exact.hedged.p99);
        assert_eq!((exact.hedged.p95, exact.hedged.p99), (4., 10.));
        Ok(())
    }
}
