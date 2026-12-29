// SPDX-License-Identifier: Apache-2.0
//! In-memory reference quantizers, graph recall checks and hybrid ranking calibration.
//! Corpus offsets are document IDs. Equal scores favor smaller IDs. Vector inputs
//! are f32, with f64 arithmetic for distances, reconstruction and diagnostics.
//! Compression ratios compare vector payloads only, excluding shared codebooks,
//! scales, graph links and any full-precision copies retained for verification.

use crate::hybrid_rank_verify::{mrr_at_k, ndcg_at_k, Judgments};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

type Check<T> = Result<T, &'static str>;

fn validate_vector(row: &[f32], dim: usize) -> Check<()> {
    if dim == 0 || row.len() != dim || !row.iter().all(|x| x.is_finite()) {
        return Err("expected a finite vector of the specified nonzero dimension");
    }
    Ok(())
}

fn dimension(rows: &[Vec<f32>]) -> Check<usize> {
    let dim = rows.first().ok_or("empty corpus")?.len();
    for row in rows {
        validate_vector(row, dim)?;
    }
    Ok(dim)
}

fn norm(row: &[f32]) -> f64 {
    row.iter()
        .map(|&x| f64::from(x).powi(2))
        .sum::<f64>()
        .sqrt()
}

// Treat equal zero vectors as identical and a single zero as orthogonal.
fn cosine(dot: f64, left: f64, right: f64) -> f64 {
    if left == 0. || right == 0. {
        return f64::from(left == right);
    }
    (dot / (left * right)).clamp(-1., 1.)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Distortion {
    pub mse: f64,
    pub max_abs_error: f64,
    /// One minus the cosine between the original and the reconstruction.
    pub cosine_distortion: f64,
}

pub fn distortion(row: &[f32], decoded: &[f64]) -> Check<Distortion> {
    validate_vector(row, decoded.len())?;
    let (mut squared, mut worst, mut dot, mut length) = (0., 0_f64, 0., 0.);
    for (&x, &y) in row.iter().zip(decoded) {
        let x = f64::from(x);
        squared += (x - y).powi(2);
        worst = worst.max((x - y).abs());
        dot += x * y;
        length += y * y;
    }
    if !squared.is_finite() || !length.is_finite() {
        return Err("nonfinite reconstruction error");
    }
    Ok(Distortion {
        mse: squared / row.len() as f64,
        max_abs_error: worst,
        cosine_distortion: if squared == 0. {
            0.
        } else {
            1. - cosine(dot, norm(row), length.sqrt())
        },
    })
}

/// Per-vector symmetric SQ8. The all-zero vector has scale zero.
#[derive(Debug, Clone, PartialEq)]
pub struct SymmetricSq8 {
    scale: f64,
    codes: Vec<i8>,
}

impl SymmetricSq8 {
    pub fn encode(row: &[f32]) -> Check<Self> {
        validate_vector(row, row.len())?;
        let scale = row.iter().map(|x| f64::from(x.abs())).fold(0., f64::max) / 127.;
        let codes = row
            .iter()
            .map(|&x| {
                if scale == 0. {
                    0
                } else {
                    (f64::from(x) / scale).round() as i8
                }
            })
            .collect();
        Ok(Self { scale, codes })
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    pub fn codes(&self) -> &[i8] {
        &self.codes
    }

    pub fn decode(&self) -> Vec<f64> {
        self.codes
            .iter()
            .map(|&x| f64::from(x) * self.scale)
            .collect()
    }

    pub fn dot(&self, other: &Self) -> Check<f64> {
        if self.codes.len() != other.codes.len() {
            return Err("SQ8 dimension mismatch");
        }
        let sum: i64 = self
            .codes
            .iter()
            .zip(&other.codes)
            .map(|(&x, &y)| i64::from(x) * i64::from(y))
            .sum();
        Ok(sum as f64 * self.scale * other.scale)
    }

    pub fn squared_l2(&self, other: &Self) -> Check<f64> {
        if self.codes.len() != other.codes.len() {
            return Err("SQ8 dimension mismatch");
        }
        Ok(self
            .codes
            .iter()
            .zip(&other.codes)
            .map(|(&x, &y)| (self.scale * f64::from(x) - other.scale * f64::from(y)).powi(2))
            .sum())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeMode {
    Global,
    PerDimension,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AffineRange {
    pub min: f64,
    pub scale: f64,
}

impl AffineRange {
    /// Fractional zero point preserves both endpoints. A constant range
    /// decodes to its minimum and needs no zero point.
    pub fn zero_point(&self) -> Option<f64> {
        (self.scale > 0.).then_some(-self.min / self.scale)
    }
}

#[derive(Debug, Clone)]
pub struct AsymmetricSq8 {
    dim: usize,
    ranges: Vec<AffineRange>,
}

impl AsymmetricSq8 {
    pub fn fit(rows: &[Vec<f32>], mode: RangeMode) -> Check<Self> {
        let dim = dimension(rows)?;
        let n = if mode == RangeMode::Global { 1 } else { dim };
        let mut bounds = vec![(f64::INFINITY, f64::NEG_INFINITY); n];
        for row in rows {
            for (i, &x) in row.iter().enumerate() {
                let (min, max) = &mut bounds[i % n];
                *min = min.min(x.into());
                *max = max.max(x.into());
            }
        }
        let ranges = bounds
            .into_iter()
            .map(|(min, max)| AffineRange {
                min,
                scale: (max - min) / 255.,
            })
            .collect();
        Ok(Self { dim, ranges })
    }

    pub fn ranges(&self) -> &[AffineRange] {
        &self.ranges
    }

    /// Saturate scores outside the fitted range.
    pub fn encode(&self, row: &[f32]) -> Check<Vec<u8>> {
        validate_vector(row, self.dim)?;
        Ok(row
            .iter()
            .zip(self.ranges.iter().cycle())
            .map(|(&x, r)| {
                if r.scale == 0. {
                    0
                } else {
                    ((f64::from(x) - r.min) / r.scale).round().clamp(0., 255.) as u8
                }
            })
            .collect())
    }

    pub fn decode(&self, codes: &[u8]) -> Check<Vec<f64>> {
        if codes.len() != self.dim {
            return Err("SQ8 dimension mismatch");
        }
        Ok(codes
            .iter()
            .zip(self.ranges.iter().cycle())
            .map(|(&c, r)| r.min + r.scale * f64::from(c))
            .collect())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PqConfig {
    pub subspaces: usize,
    pub centroids: usize,
    pub seed: u64,
    pub max_iterations: usize,
    /// Stop when no centroid moves more than this Euclidean distance.
    pub tolerance: f64,
}

// SplitMix64. Draw the first centroid uniformly, then sample in proportion
// to the squared distance to the nearest already selected centroid.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn index(&mut self, n: usize) -> usize {
        let n = n as u64;
        loop {
            let z = self.next();
            if z >= n.wrapping_neg() % n {
                return (z % n) as usize;
            }
        }
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1_u64 << 53) as f64
    }
}

fn squared_l2(row: &[f32], center: &[f64]) -> f64 {
    row.iter()
        .zip(center)
        .map(|(&x, y)| (f64::from(x) - y).powi(2))
        .sum()
}

fn nearest(row: &[f32], book: &[Vec<f64>]) -> (usize, f64) {
    book.iter()
        .enumerate()
        .map(|(i, c)| (i, squared_l2(row, c)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap()
}

fn train_book(samples: &[&[f32]], config: PqConfig, rng: &mut Rng) -> Vec<Vec<f64>> {
    let k = config.centroids;
    let width = samples[0].len();
    let mut book = Vec::with_capacity(k);
    let mut residual = vec![f64::INFINITY; samples.len()];
    let mut next = rng.index(samples.len());
    while book.len() < k {
        let center: Vec<_> = samples[next].iter().copied().map(f64::from).collect();
        for (d, row) in residual.iter_mut().zip(samples) {
            *d = d.min(squared_l2(row, &center));
        }
        book.push(center);
        let total: f64 = residual.iter().sum();
        if total == 0. {
            // All distinct subvectors already have an exact representative.
            book.resize(k, book[0].clone());
            return book;
        }
        let mut target = rng.unit() * total;
        next = residual
            .iter()
            .position(|&d| {
                target -= d;
                target < 0.
            })
            .unwrap_or_else(|| residual.iter().rposition(|&d| d > 0.).unwrap());
    }

    for _ in 0..config.max_iterations {
        let mut sums = vec![vec![0.; width]; k];
        let mut counts = vec![0; k];
        for (row, error) in samples.iter().zip(&mut residual) {
            let (j, d) = nearest(row, &book);
            *error = d;
            counts[j] += 1;
            for (sum, &x) in sums[j].iter_mut().zip(*row) {
                *sum += f64::from(x);
            }
        }
        let mut max_shift = 0_f64;
        for ((center, mut mean), count) in book.iter_mut().zip(sums).zip(counts) {
            if count == 0 {
                // Reseed each empty cluster with a different high-error sample.
                let (i, d) = residual
                    .iter_mut()
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .unwrap();
                if *d == 0. {
                    continue;
                }
                *d = 0.;
                mean = samples[i].iter().copied().map(f64::from).collect();
            } else {
                for x in &mut mean {
                    *x /= count as f64;
                }
            }
            let shift: f64 = center.iter().zip(&mean).map(|(a, b)| (a - b).powi(2)).sum();
            max_shift = max_shift.max(shift);
            *center = mean;
        }
        if max_shift.sqrt() <= config.tolerance {
            break;
        }
    }
    book
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProductQuantizer {
    dim: usize,
    books: Vec<Vec<Vec<f64>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdcMetric {
    SquaredL2,
    InnerProduct,
}

#[derive(Debug, Clone)]
pub struct AdcTable {
    values: Vec<Vec<f64>>,
}

impl AdcTable {
    pub fn values(&self) -> &[Vec<f64>] {
        &self.values
    }

    /// One lookup and addition per subspace, without decoding the vector.
    pub fn score(&self, code: &[u8]) -> Check<f64> {
        if code.len() != self.values.len() {
            return Err("PQ code length mismatch");
        }
        self.values.iter().zip(code).try_fold(0., |sum, (row, &c)| {
            Ok(sum + row.get(usize::from(c)).ok_or("invalid PQ centroid")?)
        })
    }
}

impl ProductQuantizer {
    pub fn fit(rows: &[Vec<f32>], config: PqConfig) -> Check<Self> {
        let dim = dimension(rows)?;
        if config.subspaces == 0
            || !dim.is_multiple_of(config.subspaces)
            || !(1..=256).contains(&config.centroids)
            || config.max_iterations == 0
            || !config.tolerance.is_finite()
            || config.tolerance < 0.
        {
            return Err("invalid product quantizer configuration");
        }
        let mut rng = Rng(config.seed);
        let width = dim / config.subspaces;
        let books = (0..dim)
            .step_by(width)
            .map(|start| {
                let samples: Vec<_> = rows.iter().map(|row| &row[start..start + width]).collect();
                train_book(&samples, config, &mut rng)
            })
            .collect();
        Ok(Self { dim, books })
    }

    pub fn compression_ratio(&self) -> f64 {
        (self.dim * size_of::<f32>()) as f64 / self.books.len() as f64
    }

    pub fn encode(&self, row: &[f32]) -> Check<Vec<u8>> {
        validate_vector(row, self.dim)?;
        Ok(row
            .chunks_exact(self.dim / self.books.len())
            .zip(&self.books)
            .map(|(part, book)| nearest(part, book).0 as u8)
            .collect())
    }

    pub fn decode(&self, code: &[u8]) -> Check<Vec<f64>> {
        if code.len() != self.books.len() {
            return Err("PQ code length mismatch");
        }
        let mut row = Vec::with_capacity(self.dim);
        for (book, &c) in self.books.iter().zip(code) {
            row.extend_from_slice(book.get(usize::from(c)).ok_or("invalid PQ centroid")?);
        }
        Ok(row)
    }

    /// Inner products equal cosine for unit operands. Graph search also
    /// divides by the reconstructed norm since centroids can shrink.
    pub fn adc_table(&self, query: &[f32], metric: AdcMetric) -> Check<AdcTable> {
        validate_vector(query, self.dim)?;
        let values = query
            .chunks_exact(self.dim / self.books.len())
            .zip(&self.books)
            .map(|(part, book)| {
                book.iter()
                    .map(|c| match metric {
                        AdcMetric::SquaredL2 => squared_l2(part, c),
                        AdcMetric::InnerProduct => {
                            part.iter().zip(c).map(|(&x, y)| f64::from(x) * y).sum()
                        }
                    })
                    .collect()
            })
            .collect();
        Ok(AdcTable { values })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GraphConfig {
    /// Maximum neighbors per layer, including the two adjacent layer members.
    pub m: usize,
    /// Best-first expansion budget per layer when selecting insertion links.
    pub ef_construction: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    BruteForce,
    Exact,
    Sq8,
    PqAdc,
    PqRerank { depth: usize },
}

#[derive(Debug, Clone, Copy)]
pub struct Neighbor {
    pub id: usize,
    pub score: f64,
}

// The signs of zero can differ for orthogonal vectors with equal scores.
fn score_order(a: f64, b: f64) -> Ordering {
    if a == b {
        Ordering::Equal
    } else {
        a.total_cmp(&b)
    }
}

// A max heap visits the highest score first, then the lowest document ID.
impl Ord for Neighbor {
    fn cmp(&self, other: &Self) -> Ordering {
        score_order(self.score, other.score).then(other.id.cmp(&self.id))
    }
}
impl PartialOrd for Neighbor {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Neighbor {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Neighbor {}

fn rank(hits: &mut [Neighbor]) {
    hits.sort_unstable_by(|a, b| b.cmp(a));
}

fn dot(x: &[f32], y: &[f32]) -> f64 {
    x.iter()
        .zip(y)
        .map(|(&a, &b)| f64::from(a) * f64::from(b))
        .sum()
}

/// Layer l contains the multiples of 2^l. Adjacent members are implicit,
/// keeping each layer connected even after pruning reciprocal shortcuts.
/// The extra links are selected by cosine during incremental insertion.
#[derive(Debug, PartialEq)]
struct Graph {
    shortcuts: Vec<Vec<Vec<usize>>>,
}

impl Graph {
    fn build(rows: &[Vec<f32>], norms: &[f64], config: GraphConfig) -> Check<Self> {
        if config.m < 2 || config.ef_construction < config.m {
            return Err("graph requires ef_construction >= m >= 2");
        }
        let similarity = |i: usize, j: usize| cosine(dot(&rows[i], &rows[j]), norms[i], norms[j]);
        let top = rows.len().ilog2() as usize;
        let mut graph = Self {
            shortcuts: vec![vec![vec![]; top + 1]],
        };
        let capacity = config.m - 2;
        for id in 1..rows.len() {
            let level = id.trailing_zeros() as usize;
            let mut links = vec![vec![]; level + 1];
            let mut entry = 0;
            for layer in (0..=top).rev() {
                let budget = if layer > level {
                    1
                } else {
                    config.ef_construction
                };
                let hits = graph.walk(entry, layer, budget, &mut |j| similarity(id, j));
                entry = hits[0].id;
                if layer <= level {
                    let previous = id - (1 << layer);
                    links[layer] = hits
                        .into_iter()
                        .map(|h| h.id)
                        .filter(|&j| j != previous)
                        .take(capacity)
                        .collect();
                }
            }
            for (layer, outgoing) in links.iter().enumerate() {
                for &j in outgoing {
                    let incoming = &mut graph.shortcuts[j][layer];
                    incoming.push(id);
                    if incoming.len() > capacity {
                        incoming.sort_unstable_by(|&a, &b| {
                            score_order(similarity(j, b), similarity(j, a)).then(a.cmp(&b))
                        });
                        incoming.truncate(capacity);
                    }
                }
            }
            graph.shortcuts.push(links);
        }
        Ok(graph)
    }

    // Increasing the budget extends the same expansion sequence. Retaining
    // every discovered candidate makes the exact-score top-k recall monotone.
    fn walk(
        &self,
        entry: usize,
        layer: usize,
        budget: usize,
        score: &mut impl FnMut(usize) -> f64,
    ) -> Vec<Neighbor> {
        let start = Neighbor {
            id: entry,
            score: score(entry),
        };
        let mut frontier = BinaryHeap::from([start]);
        let mut seen = BTreeSet::from([entry]);
        let mut hits = vec![start];
        let stride = 1 << layer;
        for _ in 0..budget {
            let Some(Neighbor { id, .. }) = frontier.pop() else {
                break;
            };
            let adjacent = [
                id.checked_sub(stride),
                (id + stride < self.shortcuts.len()).then_some(id + stride),
            ];
            for j in adjacent
                .into_iter()
                .flatten()
                .chain(self.shortcuts[id][layer].iter().copied())
            {
                if seen.insert(j) {
                    let hit = Neighbor {
                        id: j,
                        score: score(j),
                    };
                    frontier.push(hit);
                    hits.push(hit);
                }
            }
        }
        rank(&mut hits);
        hits
    }

    fn search(&self, ef_search: usize, mut score: impl FnMut(usize) -> f64) -> Vec<Neighbor> {
        let mut entry = 0;
        for layer in (1..self.shortcuts[0].len()).rev() {
            entry = self.walk(entry, layer, 1, &mut score)[0].id;
        }
        self.walk(entry, 0, ef_search, &mut score)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub hits: Vec<Neighbor>,
    /// Unique document scores across layers, plus exact rerank evaluations.
    /// Excludes ADC table construction and independent ground truth.
    pub distance_evaluations: usize,
    /// PQ order before exact reranking, empty for all other modes.
    pub rerank_candidates: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecallReport {
    pub recall_at_k: f64,
    pub precision_at_k: f64,
    /// First hit in the exact top k, with zero for a miss.
    pub mrr: f64,
    /// Mean corpus reconstruction distortion of the candidate representation.
    pub mean_cosine_distortion: f64,
    pub compression_ratio: f64,
    /// Total document evaluations over all queries.
    pub distance_evaluations: usize,
    pub recall_before_rerank: Option<f64>,
}

/// The reference index retains originals for ground truth and reranking.
/// SQ8 quantizes both operands. PQ keeps the query in full precision.
pub struct RecallIndex<'a> {
    rows: &'a [Vec<f32>],
    norms: Vec<f64>,
    graph: Graph,
    sq: Vec<SymmetricSq8>,
    sq_norms: Vec<f64>,
    pq: ProductQuantizer,
    codes: Vec<Vec<u8>>,
    pq_norms: Vec<f64>,
    sq_distortion: f64,
    pq_distortion: f64,
}

impl<'a> RecallIndex<'a> {
    pub fn build(rows: &'a [Vec<f32>], graph: GraphConfig, config: PqConfig) -> Check<Self> {
        let pq = ProductQuantizer::fit(rows, config)?;
        let norms: Vec<_> = rows.iter().map(|row| norm(row)).collect();
        let graph = Graph::build(rows, &norms, graph)?;
        let mut sq = Vec::new();
        let mut sq_norms = Vec::new();
        let mut codes = Vec::new();
        let mut pq_norms = Vec::new();
        let (mut sq_distortion, mut pq_distortion) = (0., 0.);
        for row in rows {
            let quantized = SymmetricSq8::encode(row)?;
            sq_distortion += distortion(row, &quantized.decode())?.cosine_distortion;
            sq_norms.push(quantized.dot(&quantized)?.sqrt());
            sq.push(quantized);
            let code = pq.encode(row)?;
            let decoded = pq.decode(&code)?;
            pq_norms.push(decoded.iter().map(|x| x * x).sum::<f64>().sqrt());
            pq_distortion += distortion(row, &decoded)?.cosine_distortion;
            codes.push(code);
        }
        Ok(Self {
            rows,
            norms,
            graph,
            sq,
            sq_norms,
            pq,
            codes,
            pq_norms,
            sq_distortion: sq_distortion / rows.len() as f64,
            pq_distortion: pq_distortion / rows.len() as f64,
        })
    }

    /// ef_search bounds base-layer expansions. Brute force ignores it.
    /// Holding the budget fixed gives every rerank depth the same PQ order.
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        ef_search: usize,
        mode: SearchMode,
    ) -> Check<SearchResult> {
        validate_vector(query, self.rows[0].len())?;
        let depth = match mode {
            SearchMode::PqRerank { depth } => depth,
            _ => k,
        };
        if k == 0
            || depth < k
            || depth > self.rows.len()
            || (mode != SearchMode::BruteForce && ef_search < depth)
        {
            return Err("require 1 <= k <= depth <= corpus size and ef_search >= depth");
        }
        let length = norm(query);
        let exact = |i: usize| cosine(dot(query, &self.rows[i]), length, self.norms[i]);
        if mode == SearchMode::BruteForce {
            let mut hits: Vec<_> = (0..self.rows.len())
                .map(|id| Neighbor {
                    id,
                    score: exact(id),
                })
                .collect();
            rank(&mut hits);
            hits.truncate(k);
            return Ok(SearchResult {
                hits,
                distance_evaluations: self.rows.len(),
                rerank_candidates: vec![],
            });
        }

        let mut cache = BTreeMap::new();
        let mut traverse = |score: &dyn Fn(usize) -> f64| {
            self.graph.search(ef_search, |id| {
                *cache.entry(id).or_insert_with(|| score(id))
            })
        };
        let mut hits = match mode {
            SearchMode::Exact => traverse(&exact),
            SearchMode::Sq8 => {
                let q = SymmetricSq8::encode(query)?;
                let q_norm = q.dot(&q)?.sqrt();
                // Both operands were validated against the index dimension.
                traverse(&|i| cosine(q.dot(&self.sq[i]).unwrap(), q_norm, self.sq_norms[i]))
            }
            SearchMode::PqAdc | SearchMode::PqRerank { .. } => {
                let table = self.pq.adc_table(query, AdcMetric::InnerProduct)?;
                // Codes are private and came from this very codebook.
                traverse(&|i| {
                    cosine(
                        table.score(&self.codes[i]).unwrap(),
                        length,
                        self.pq_norms[i],
                    )
                })
            }
            SearchMode::BruteForce => unreachable!(),
        };
        hits.truncate(depth);
        let mut rerank_candidates = Vec::new();
        if matches!(mode, SearchMode::PqRerank { .. }) {
            for hit in &mut hits {
                rerank_candidates.push(hit.id);
                hit.score = exact(hit.id);
            }
            rank(&mut hits);
            hits.truncate(k);
        }
        Ok(SearchResult {
            distance_evaluations: cache.len() + rerank_candidates.len(),
            rerank_candidates,
            hits,
        })
    }

    /// Each query has exactly k relevant documents, so precision and recall
    /// coincide for a full result list. For reranking, every true neighbor in
    /// the first R must survive, including all hits from the first k.
    pub fn verify(
        &self,
        queries: &[Vec<f32>],
        k: usize,
        ef_search: usize,
        mode: SearchMode,
    ) -> Check<RecallReport> {
        if queries.is_empty() {
            return Err("empty query set");
        }
        let (mut recall, mut precision, mut mrr, mut before) = (0., 0., 0., 0.);
        let mut evaluations = 0;
        for query in queries {
            let truth: BTreeSet<_> = self
                .search(query, k, 0, SearchMode::BruteForce)?
                .hits
                .into_iter()
                .map(|h| h.id)
                .collect();
            let result = self.search(query, k, ef_search, mode)?;
            evaluations += result.distance_evaluations;
            let found = result.hits.iter().filter(|h| truth.contains(&h.id)).count();
            recall += found as f64 / truth.len() as f64;
            precision += found as f64 / result.hits.len() as f64;
            if let Some(i) = result.hits.iter().position(|h| truth.contains(&h.id)) {
                mrr += 1. / (i + 1) as f64;
            }
            if let SearchMode::PqRerank { .. } = mode {
                let prefix_hits = |n| {
                    result
                        .rerank_candidates
                        .iter()
                        .take(n)
                        .filter(|id| truth.contains(id))
                        .count()
                };
                let baseline = prefix_hits(k);
                if found < baseline || found != prefix_hits(result.rerank_candidates.len()) {
                    return Err("rerank lost a ground-truth neighbor");
                }
                before += baseline as f64 / k as f64;
            }
        }
        let (mean_cosine_distortion, compression_ratio) = match mode {
            SearchMode::BruteForce | SearchMode::Exact => (0., 1.),
            SearchMode::Sq8 => (self.sq_distortion, 4.),
            SearchMode::PqAdc | SearchMode::PqRerank { .. } => {
                (self.pq_distortion, self.pq.compression_ratio())
            }
        };
        let n = queries.len() as f64;
        Ok(RecallReport {
            recall_at_k: recall / n,
            precision_at_k: precision / n,
            mrr: mrr / n,
            mean_cosine_distortion,
            compression_ratio,
            distance_evaluations: evaluations,
            recall_before_rerank: matches!(mode, SearchMode::PqRerank { .. }).then_some(before / n),
        })
    }
}

fn finite_scores(scores: &[f64]) -> Check<()> {
    if scores.is_empty() || scores.iter().any(|s| !s.is_finite()) {
        return Err("expected nonempty finite scores");
    }
    Ok(())
}

/// Constant queries map to zeros. Scale before subtraction if the span
/// would overflow, even though the endpoints themselves are finite.
pub fn min_max(scores: &[f64]) -> Check<Vec<f64>> {
    finite_scores(scores)?;
    let min = scores.iter().copied().fold(f64::INFINITY, f64::min);
    let max = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if min == max {
        return Ok(vec![0.; scores.len()]);
    }
    let factor = if (max - min).is_finite() { 1. } else { 0.5 };
    let span = max * factor - min * factor;
    Ok(scores
        .iter()
        .map(|&s| (s * factor - min * factor) / span)
        .collect())
}

/// Population standard deviation. The preliminary affine transformation
/// keeps both moments bounded and leaves nonconstant z-scores invariant.
pub fn z_score(scores: &[f64]) -> Check<Vec<f64>> {
    let mut values = min_max(scores)?;
    let n = scores.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    let deviation = (values.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
    if deviation > 0. {
        for x in &mut values {
            *x = (*x - mean) / deviation;
        }
    }
    Ok(values)
}

#[derive(Debug, Clone, Copy)]
pub struct PlattConfig {
    pub l2: f64,
    pub smooth_targets: bool,
    pub max_iterations: usize,
    pub tolerance: f64,
}

impl Default for PlattConfig {
    fn default() -> Self {
        Self {
            l2: 1e-3,
            smooth_targets: true,
            max_iterations: 100,
            tolerance: 1e-9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlattModel {
    pub a: f64,
    pub b: f64,
    /// Mean hard-label NLL with the input scores interpreted as logits.
    pub nll_before: f64,
    /// Mean hard-label NLL after calibration, excluding the L2 penalty.
    pub nll_after: f64,
    pub iterations: usize,
}

fn sigmoid(z: f64) -> f64 {
    let e = (-z.abs()).exp();
    if z >= 0. {
        1. / (1. + e)
    } else {
        e / (1. + e)
    }
}

fn logistic_loss(z: f64, target: f64) -> f64 {
    z.max(0.) - target * z + (-z.abs()).exp().ln_1p()
}

impl PlattModel {
    pub fn probability(&self, score: f64) -> Check<f64> {
        if !score.is_finite() || !self.a.is_finite() || !self.b.is_finite() {
            return Err("invalid logit or Platt coefficients");
        }
        Ok(sigmoid(self.a * score + self.b).clamp(f64::MIN_POSITIVE, 1. - f64::EPSILON))
    }

    /// Damped Newton minimization of summed binary cross-entropy plus
    /// l2 * a² / 2. Centering scores changes only the unpenalized intercept.
    pub fn fit(samples: &[(f64, bool)], config: PlattConfig) -> Check<Self> {
        if samples.is_empty()
            || samples.iter().any(|(s, _)| !s.is_finite())
            || !config.l2.is_finite()
            || config.l2 <= 0.
            || !config.tolerance.is_finite()
            || config.tolerance <= 0.
            || config.max_iterations == 0
        {
            return Err("invalid Platt data or configuration");
        }
        let positives = samples.iter().filter(|(_, y)| *y).count();
        let negatives = samples.len() - positives;
        if !config.smooth_targets && (positives == 0 || negatives == 0) {
            return Err("unsmoothed logistic fit needs both labels");
        }
        let (low, high) = if config.smooth_targets {
            (
                1. / (negatives as f64 + 2.),
                (positives as f64 + 1.) / (positives as f64 + 2.),
            )
        } else {
            (0., 1.)
        };
        let min = samples.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let max = samples
            .iter()
            .map(|p| p.0)
            .fold(f64::NEG_INFINITY, f64::max);
        let center = 0.5 * min + 0.5 * max;
        let data: Vec<_> = samples
            .iter()
            .map(|&(s, y)| (s - center, if y { high } else { low }))
            .collect();
        let objective = |a: f64, b: f64| {
            0.5 * config.l2 * a * a
                + data
                    .iter()
                    .map(|&(x, y)| logistic_loss(a * x + b, y))
                    .sum::<f64>()
        };
        let nll = |a: f64, b: f64| {
            samples
                .iter()
                .map(|&(s, y)| logistic_loss(a * s + b, f64::from(y)))
                .sum::<f64>()
                / samples.len() as f64
        };
        let (mut a, mut b) = (0., 0.);
        for iteration in 0..=config.max_iterations {
            let (mut ga, mut gb) = (config.l2 * a, 0.);
            let (mut aa, mut ab, mut bb) = (config.l2, 0., 0.);
            for &(x, y) in &data {
                let z = a * x + b;
                let p = sigmoid(z);
                let weight = p * sigmoid(-z);
                ga += (p - y) * x;
                gb += p - y;
                aa += weight * x * x;
                ab += weight * x;
                bb += weight;
            }
            let det = aa * bb - ab * ab;
            if !det.is_finite() || det <= 0. {
                return Err("singular or nonfinite Platt Hessian");
            }
            let da = (bb * ga - ab * gb) / det;
            let db = (aa * gb - ab * ga) / det;
            let decrement = ga * da + gb * db;
            if !decrement.is_finite() || decrement < 0. {
                return Err("invalid Platt Newton decrement");
            }
            if decrement.sqrt() <= config.tolerance {
                let b = b - a * center;
                let nll_before = nll(1., 0.);
                let nll_after = nll(a, b);
                if !nll_before.is_finite() || !nll_after.is_finite() {
                    return Err("nonfinite Platt diagnostics");
                }
                return Ok(Self {
                    a,
                    b,
                    nll_before,
                    nll_after,
                    iterations: iteration,
                });
            }
            if iteration == config.max_iterations {
                break;
            }
            // The log of the logistic curvature has derivative 1 - 2p in
            // [-1, 1]. A logit change <= 0.5 bounds Hessian growth by
            // exp(0.5) < 2, guaranteeing descent. Accept such steps directly
            // when the improvement is smaller than the rounding error in NLL.
            let max_change = da.abs() * (max - center).abs().max((min - center).abs()) + db.abs();
            let mut step = 1.;
            if max_change > 0.5 {
                let loss = objective(a, b);
                while step * max_change > 0.5 {
                    let candidate = objective(a - step * da, b - step * db);
                    if candidate.is_finite() && candidate <= loss - 1e-4 * step * decrement {
                        break;
                    }
                    step *= 0.5;
                    if step < f64::EPSILON {
                        return Err("Platt line search failed");
                    }
                }
            }
            a -= step * da;
            b -= step * db;
        }
        Err("Platt iteration limit reached")
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Normalization {
    Raw,
    MinMax,
    ZScore,
    Platt(PlattModel),
}

impl Normalization {
    pub fn apply(self, scores: &[f64]) -> Check<Vec<f64>> {
        finite_scores(scores)?;
        match self {
            Self::Raw => Ok(scores.to_vec()),
            Self::MinMax => min_max(scores),
            Self::ZScore => z_score(scores),
            Self::Platt(model) => scores.iter().map(|&s| model.probability(s)).collect(),
        }
    }
}

/// Parallel arrays in document ID order. Positive grades count for MRR.
#[derive(Debug, Clone)]
pub struct FusionQuery {
    pub bm25: Vec<f64>,
    pub dense: Vec<f64>,
    pub cross_encoder: Option<Vec<f64>>,
    pub relevance: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct RerankConfig {
    pub rerank_k: usize,
    pub beta: f64,
    /// Applied only to the selected prefix.
    pub normalization: Normalization,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepPoint {
    pub alpha: f64,
    pub ndcg_at_10: f64,
    pub mrr: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gains {
    pub ndcg_at_10: f64,
    pub mrr: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlphaSweep {
    pub table: Vec<SweepPoint>,
    pub alpha_ndcg: f64,
    pub alpha_mrr: f64,
    /// Absolute gains of each metric's optimum over the corresponding
    /// endpoint under the same reranking policy.
    pub over_bm25: Gains,
    pub over_dense: Gains,
}

fn blend(a: f64, b: f64, weight: f64) -> Check<f64> {
    let value = weight * a + (1. - weight) * b;
    if !value.is_finite() {
        return Err("nonfinite blended score");
    }
    Ok(value)
}

fn rerank_prefix(hits: &mut [Neighbor], scores: &[f64], config: RerankConfig) -> Check<()> {
    let n = hits.len().min(config.rerank_k);
    let prefix = &mut hits[..n];
    let selected: Vec<_> = prefix.iter().map(|h| scores[h.id]).collect();
    let calibrated = config.normalization.apply(&selected)?;
    for (hit, ce) in prefix.iter_mut().zip(calibrated) {
        hit.score = blend(ce, hit.score, config.beta)?;
    }
    rank(prefix);
    Ok(())
}

/// Evaluate steps + 1 grid points. Alpha weights dense scores, beta weights
/// cross-encoder scores. Tied optima favor the smallest alpha. Train any
/// Platt models on separate calibration data before evaluating this sweep.
pub fn alpha_sweep(
    queries: &[FusionQuery],
    steps: usize,
    bm25: Normalization,
    dense: Normalization,
    rerank: Option<RerankConfig>,
) -> Check<AlphaSweep> {
    if queries.is_empty()
        || steps == 0
        || rerank.is_some_and(|r| r.rerank_k == 0 || !(0. ..=1.).contains(&r.beta))
    {
        return Err("invalid query set, alpha grid or rerank parameters");
    }
    let mut table = Vec::new();
    table
        .try_reserve_exact(steps.checked_add(1).ok_or("alpha grid overflow")?)
        .map_err(|_| "alpha grid too large")?;
    for i in 0..=steps {
        table.push(SweepPoint {
            alpha: i as f64 / steps as f64,
            ndcg_at_10: 0.,
            mrr: 0.,
        });
    }
    for query in queries {
        let n = query.relevance.len();
        if query.bm25.len() != n
            || query.dense.len() != n
            || query.cross_encoder.as_ref().is_some_and(|v| v.len() != n)
        {
            return Err("score and relevance length mismatch");
        }
        let lexical = bm25.apply(&query.bm25)?;
        let semantic = dense.apply(&query.dense)?;
        if let Some(scores) = &query.cross_encoder {
            finite_scores(scores)?;
        }
        let judgments: Judgments = query
            .relevance
            .iter()
            .enumerate()
            .map(|(i, &g)| (i as u64, g))
            .collect();
        for point in &mut table {
            let mut hits = Vec::with_capacity(n);
            for id in 0..n {
                hits.push(Neighbor {
                    id,
                    score: blend(semantic[id], lexical[id], point.alpha)?,
                });
            }
            rank(&mut hits);
            if let Some(config) = rerank {
                let scores = query
                    .cross_encoder
                    .as_deref()
                    .ok_or("missing cross-encoder scores")?;
                rerank_prefix(&mut hits, scores, config)?;
            }
            let ids: Vec<_> = hits.iter().map(|h| h.id as u64).collect();
            point.ndcg_at_10 += ndcg_at_k(&ids, &judgments, 10);
            point.mrr += mrr_at_k(&[(&ids, &judgments)], n);
        }
    }
    for point in &mut table {
        point.ndcg_at_10 /= queries.len() as f64;
        point.mrr /= queries.len() as f64;
    }
    let mut best_ndcg = table[0];
    let mut best_mrr = table[0];
    for &point in &table {
        if point.ndcg_at_10 > best_ndcg.ndcg_at_10 {
            best_ndcg = point;
        }
        if point.mrr > best_mrr.mrr {
            best_mrr = point;
        }
    }
    let gains = |base: SweepPoint| Gains {
        ndcg_at_10: best_ndcg.ndcg_at_10 - base.ndcg_at_10,
        mrr: best_mrr.mrr - base.mrr,
    };
    Ok(AlphaSweep {
        alpha_ndcg: best_ndcg.alpha,
        alpha_mrr: best_mrr.alpha,
        over_bm25: gains(table[0]),
        over_dense: gains(table[steps]),
        table,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct OperatingPoint {
    pub config_id: String,
    pub latency_us: u64,
    pub recall_at_k: f64,
    pub memory_bytes: u64,
    /// Descriptive only. QPS need not be the reciprocal of single-query latency.
    pub qps_estimate: f64,
}

impl OperatingPoint {
    pub fn dominates(&self, other: &Self, include_memory: bool) -> bool {
        self.latency_us <= other.latency_us
            && self.recall_at_k >= other.recall_at_k
            && (!include_memory || self.memory_bytes <= other.memory_bytes)
            && (self.latency_us < other.latency_us
                || self.recall_at_k > other.recall_at_k
                || (include_memory && self.memory_bytes < other.memory_bytes))
    }
}

#[derive(Debug, PartialEq)]
pub struct DominanceMargin<'a> {
    pub dominated: &'a str,
    pub witness: &'a str,
    pub latency_saved_us: u64,
    pub recall_gain: f64,
    pub memory_saved_bytes: Option<u64>,
}

impl<'a> DominanceMargin<'a> {
    fn between(witness: &'a OperatingPoint, point: &'a OperatingPoint, memory: bool) -> Self {
        Self {
            dominated: &point.config_id,
            witness: &witness.config_id,
            latency_saved_us: point.latency_us - witness.latency_us,
            recall_gain: witness.recall_at_k - point.recall_at_k,
            memory_saved_bytes: memory.then(|| point.memory_bytes - witness.memory_bytes),
        }
    }
}

#[derive(Debug)]
pub struct ParetoFrontier<'a> {
    /// Ascending latency, then higher recall, smaller memory and lexical ID.
    pub points: Vec<&'a OperatingPoint>,
    pub margins: Vec<DominanceMargin<'a>>,
    pub normalized_aupc: f64,
    include_memory: bool,
    max_latency: u64,
}

fn point_order(a: &OperatingPoint, b: &OperatingPoint) -> Ordering {
    a.latency_us
        .cmp(&b.latency_us)
        .then(score_order(b.recall_at_k, a.recall_at_k))
        .then(a.memory_bytes.cmp(&b.memory_bytes))
        .then(a.config_id.cmp(&b.config_id))
}

fn validate_points(points: &[OperatingPoint], max_latency: u64) -> Check<()> {
    let mut ids = BTreeSet::new();
    if points.is_empty()
        || max_latency == 0
        || points.iter().any(|p| {
            p.config_id.is_empty()
                || !ids.insert(&p.config_id)
                || p.latency_us > max_latency
                || !(0. ..=1.).contains(&p.recall_at_k)
                || !p.qps_estimate.is_finite()
                || p.qps_estimate < 0.
        })
    {
        return Err("invalid operating points or reference latency");
    }
    Ok(())
}

// Union of rectangles from (latency, recall) to (max_latency, 0). Integrate
// the best attainable recall at each SLA, also for a 3D frontier projection.
fn area(points: &[&OperatingPoint], max_latency: u64) -> f64 {
    let mut best = 0_f64;
    let mut total = 0.;
    let mut previous = 0;
    for point in points {
        total += (point.latency_us - previous) as f64 * best;
        best = best.max(point.recall_at_k);
        previous = point.latency_us;
    }
    (total + (max_latency - previous) as f64 * best) / max_latency as f64
}

impl<'a> ParetoFrontier<'a> {
    /// Equal objective vectors do not dominate one another. Keep the
    /// reference latency fixed when comparing areas across benchmarks.
    pub fn compute(
        all: &'a [OperatingPoint],
        include_memory: bool,
        max_latency: u64,
    ) -> Check<Self> {
        validate_points(all, max_latency)?;
        let mut points: Vec<_> = all
            .iter()
            .filter(|p| !all.iter().any(|q| q.dominates(p, include_memory)))
            .collect();
        points.sort_unstable_by(|a, b| point_order(a, b));
        let mut margins = Vec::new();
        for p in all {
            if let Some(&witness) = points.iter().find(|q| q.dominates(p, include_memory)) {
                margins.push(DominanceMargin::between(witness, p, include_memory));
            }
        }
        let frontier = Self {
            normalized_aupc: area(&points, max_latency),
            points,
            margins,
            include_memory,
            max_latency,
        };
        frontier.verify(all)?;
        Ok(frontier)
    }

    /// Check the partition, pairwise non-dominance and a strict frontier
    /// witness with exact per-objective margins for every excluded point.
    pub fn verify(&self, all: &[OperatingPoint]) -> Check<()> {
        validate_points(all, self.max_latency)?;
        let mut remaining: BTreeMap<_, _> = all.iter().map(|p| (p.config_id.as_str(), p)).collect();
        for &p in &self.points {
            if remaining.remove(p.config_id.as_str()) != Some(p)
                || self
                    .points
                    .iter()
                    .any(|q| q.dominates(p, self.include_memory))
            {
                return Err("invalid or dominated frontier member");
            }
        }
        for margin in &self.margins {
            let p = remaining
                .remove(margin.dominated)
                .ok_or("invalid dominated point")?;
            let witness = self
                .points
                .iter()
                .find(|q| q.config_id == margin.witness)
                .ok_or("missing frontier witness")?;
            if !witness.dominates(p, self.include_memory)
                || *margin != DominanceMargin::between(witness, p, self.include_memory)
            {
                return Err("invalid dominance margin");
            }
        }
        if !remaining.is_empty()
            || !self.points.is_sorted_by(|a, b| !point_order(a, b).is_gt())
            || self.normalized_aupc != area(&self.points, self.max_latency)
        {
            return Err("incomplete or inconsistent frontier");
        }
        Ok(())
    }

    /// Highest recall under an inclusive SLA, preferring lower latency on ties.
    pub fn best_under_latency(&self, ceiling_us: u64) -> Option<&'a OperatingPoint> {
        self.points
            .iter()
            .copied()
            .filter(|p| p.latency_us <= ceiling_us)
            .min_by(|a, b| score_order(b.recall_at_k, a.recall_at_k).then(point_order(a, b)))
    }

    pub fn fastest_at_recall(&self, floor: f64) -> Check<Option<&'a OperatingPoint>> {
        if !(0. ..=1.).contains(&floor) {
            return Err("invalid recall floor");
        }
        Ok(self.points.iter().copied().find(|p| p.recall_at_k >= floor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-8, "{a} != {b}");
    }

    fn vectors(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut rng = Rng(seed);
        (0..n)
            .map(|_| (0..dim).map(|_| (2. * rng.unit() - 1.) as f32).collect())
            .collect()
    }

    fn config(subspaces: usize, centroids: usize) -> PqConfig {
        PqConfig {
            subspaces,
            centroids,
            seed: 42,
            max_iterations: 40,
            tolerance: 1e-9,
        }
    }

    #[test]
    fn symmetric_endpoints_and_half_steps() {
        let row = [-127., -0.5, 0., 1.5, 127.];
        let q = SymmetricSq8::encode(&row).unwrap();
        assert_eq!(q.scale(), 1.);
        assert_eq!(q.codes(), [-127, -1, 0, 2, 127]);
        let error = distortion(&row, &q.decode()).unwrap();
        assert_eq!(error.max_abs_error, q.scale() / 2.);
        close(error.mse, 0.1);
        assert!(error.cosine_distortion < 1e-5);
        for row in vectors(48, 32, 87) {
            let q = SymmetricSq8::encode(&row).unwrap();
            let e = distortion(&row, &q.decode()).unwrap();
            assert!(e.max_abs_error <= q.scale() / 2.);
            assert!(e.mse <= (q.scale() / 2.).powi(2));
            assert!(e.cosine_distortion < 0.0001);
        }
    }

    #[test]
    fn constant_and_zero_vectors_round_trip() {
        for x in [0., -7., 8.] {
            let rows = vec![vec![x; 3]];
            let q = SymmetricSq8::encode(&rows[0]).unwrap();
            assert_eq!(q.scale(), f64::from(x.abs()) / 127.);
            assert_eq!(q.decode(), vec![f64::from(x); 3]);
            let fit = AsymmetricSq8::fit(&rows, RangeMode::Global).unwrap();
            assert_eq!(fit.ranges()[0].zero_point(), None);
            assert_eq!(fit.encode(&rows[0]).unwrap(), vec![0; 3]);
            assert_eq!(fit.decode(&[0, 100, 255]).unwrap(), q.decode());
            assert_eq!(
                distortion(&rows[0], &q.decode()).unwrap().cosine_distortion,
                0.
            );
        }
    }

    #[test]
    fn symmetric_dot_and_distance_account_for_different_scales() {
        let a = SymmetricSq8::encode(&[0.3, -1., 0.75]).unwrap();
        let b = SymmetricSq8::encode(&[-15., 3., 1.]).unwrap();
        let (x, y) = (a.decode(), b.decode());
        close(
            a.dot(&b).unwrap(),
            x.iter().zip(&y).map(|(i, j)| i * j).sum(),
        );
        close(
            a.squared_l2(&b).unwrap(),
            x.iter().zip(&y).map(|(i, j)| (i - j).powi(2)).sum(),
        );
        assert_eq!(a.squared_l2(&a).unwrap(), 0.);
        let short = SymmetricSq8::encode(&[1.]).unwrap();
        assert!(a.dot(&short).is_err());
        assert!(a.squared_l2(&short).is_err());
    }

    #[test]
    fn reconstruction_metrics_have_known_values() {
        let d = distortion(&[3., 4.], &[0., 5.]).unwrap();
        close(d.mse, 5.);
        close(d.max_abs_error, 3.);
        close(d.cosine_distortion, 0.2);
        close(distortion(&[1.], &[-1.]).unwrap().cosine_distortion, 2.);
        close(distortion(&[1.], &[0.]).unwrap().cosine_distortion, 1.);
    }

    #[test]
    fn affine_global_includes_both_endpoints_and_saturates() {
        let rows = vec![vec![-1., -0.4, 0.], vec![0.3, 0.5, 1.]];
        let fit = AsymmetricSq8::fit(&rows, RangeMode::Global).unwrap();
        let r = fit.ranges()[0];
        close(r.scale, 2. / 255.);
        close(r.zero_point().unwrap(), 127.5);
        assert_eq!(fit.encode(&[-2., 0., 2.]).unwrap(), [0, 128, 255]);
        for row in &rows {
            let codes = fit.encode(row).unwrap();
            let decoded = fit.decode(&codes).unwrap();
            let d = distortion(row, &decoded).unwrap();
            assert!(d.max_abs_error <= r.scale / 2.);
            assert!(d.mse <= (r.scale / 2.).powi(2));
            assert!(d.cosine_distortion < 1e-4);
        }
    }

    #[test]
    fn column_ranges_preserve_small_features_and_constants() {
        let rows = vec![
            vec![-1000., 1., 3.],
            vec![0.2, 1.125, 3.],
            vec![1000., 1.5, 3.],
        ];
        let fit = AsymmetricSq8::fit(&rows, RangeMode::PerDimension).unwrap();
        assert_eq!(fit.ranges().len(), 3);
        assert_eq!(fit.encode(&rows[2]).unwrap(), [255, 255, 0]);
        assert_eq!(fit.ranges()[2].scale, 0.);
        for row in &rows {
            let decoded = fit.decode(&fit.encode(row).unwrap()).unwrap();
            for ((x, y), range) in row.iter().zip(decoded).zip(fit.ranges()) {
                assert!((f64::from(*x) - y).abs() <= range.scale / 2.);
            }
        }
        let global = AsymmetricSq8::fit(&rows, RangeMode::Global).unwrap();
        let feature_error =
            |q: &AsymmetricSq8| (q.decode(&q.encode(&rows[1]).unwrap()).unwrap()[1] - 1.125).abs();
        assert!(feature_error(&fit) < feature_error(&global));
    }

    #[test]
    fn reject_invalid_vectors_and_reconstructions() {
        assert!(SymmetricSq8::encode(&[]).is_err());
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(SymmetricSq8::encode(&[x]).is_err());
            assert!(AsymmetricSq8::fit(&[vec![x]], RangeMode::Global).is_err());
            assert!(ProductQuantizer::fit(&[vec![x]], config(1, 1)).is_err());
        }
        let q = AsymmetricSq8::fit(&[vec![1.]], RangeMode::Global).unwrap();
        assert!(q.encode(&[]).is_err());
        assert!(q.decode(&[0, 0]).is_err());
        assert!(distortion(&[1.], &[f64::INFINITY]).is_err());
        assert!(distortion(&[1., 2.], &[1.]).is_err());
    }

    #[test]
    fn seeded_pq_is_reproducible_and_lloyd_reduces_error() {
        let rows = vectors(150, 8, 41);
        let params = config(2, 5);
        let fit = |config| ProductQuantizer::fit(&rows, config).unwrap();
        let pq = fit(params);
        assert_eq!(pq, fit(params));
        assert_ne!(pq, fit(PqConfig { seed: 12, ..params }));
        let error = |q: &ProductQuantizer| {
            rows.iter()
                .map(|row| {
                    let reconstruction = q.decode(&q.encode(row).unwrap()).unwrap();
                    distortion(row, &reconstruction).unwrap().mse
                })
                .sum::<f64>()
        };
        let first = fit(PqConfig {
            max_iterations: 1,
            ..params
        });
        assert!(error(&pq) < error(&first));
        assert_eq!(
            first,
            fit(PqConfig {
                tolerance: 1e6,
                ..params
            })
        );
    }

    #[test]
    fn pq_exact_for_repeated_subvectors_and_spare_centroids() {
        let rows = vec![
            vec![1., 2., 0., 0.],
            vec![1., 2., 4., 7.],
            vec![2., 3., 0., 0.],
            vec![2., 3., 4., 7.],
        ];
        for k in [2, 3, 10] {
            let pq = ProductQuantizer::fit(&rows, config(2, k)).unwrap();
            for row in &rows {
                let code = pq.encode(row).unwrap();
                assert_eq!(code.len(), 2);
                assert_eq!(distortion(row, &pq.decode(&code).unwrap()).unwrap().mse, 0.);
            }
        }
    }

    #[test]
    fn single_centroid_is_the_subspace_mean() {
        let rows = vec![vec![-2., 1., 6., 0.], vec![4., 3., 0., 8.]];
        let pq = ProductQuantizer::fit(&rows, config(2, 1)).unwrap();
        assert_eq!(pq.decode(&[0, 0]).unwrap(), [1., 2., 3., 4.]);
        assert_eq!(pq.compression_ratio(), 8.);
    }

    #[test]
    fn adc_squared_l2_matches_decoding_for_every_code() {
        let pq = ProductQuantizer::fit(&vectors(32, 6, 9), config(2, 6)).unwrap();
        let query = [0.2, 2., 1., -3., 0.4, 0.];
        let table = pq.adc_table(&query, AdcMetric::SquaredL2).unwrap();
        assert_eq!(table.values().len(), 2);
        for i in 0..6 {
            for j in 0..6 {
                let decoded = pq.decode(&[i, j]).unwrap();
                let expected: f64 = query
                    .iter()
                    .zip(decoded)
                    .map(|(&x, y)| (f64::from(x) - y).powi(2))
                    .sum();
                close(table.score(&[i, j]).unwrap(), expected);
            }
        }
    }

    #[test]
    fn adc_inner_product_matches_decoded_vectors() {
        let rows = vectors(70, 12, 72);
        let pq = ProductQuantizer::fit(&rows, config(4, 7)).unwrap();
        for query in vectors(8, 12, 100) {
            let table = pq.adc_table(&query, AdcMetric::InnerProduct).unwrap();
            assert!(table.values().iter().all(|v| v.len() == 7));
            for row in &rows {
                let code = pq.encode(row).unwrap();
                let decoded = pq.decode(&code).unwrap();
                let expected: f64 = query
                    .iter()
                    .zip(decoded)
                    .map(|(&x, y)| f64::from(x) * y)
                    .sum();
                close(table.score(&code).unwrap(), expected);
            }
        }
    }

    #[test]
    fn invalid_pq_configurations_and_codes_are_rejected() {
        let rows = [vec![1.; 4]];
        let params = config(2, 2);
        for bad in [
            config(0, 1),
            config(3, 1),
            config(1, 0),
            config(1, 257),
            PqConfig {
                tolerance: f64::NAN,
                ..params
            },
            PqConfig {
                max_iterations: 0,
                ..params
            },
        ] {
            assert!(ProductQuantizer::fit(&rows, bad).is_err());
        }
        for bad in [vec![], vec![vec![]], vec![vec![0.; 4], vec![1.]]] {
            assert!(ProductQuantizer::fit(&bad, params).is_err());
        }
        let pq = ProductQuantizer::fit(&rows, params).unwrap();
        assert!(pq.encode(&[1.; 2]).is_err());
        assert!(pq
            .adc_table(&[f32::INFINITY; 4], AdcMetric::InnerProduct)
            .is_err());
        let adc = pq.adc_table(&rows[0], AdcMetric::SquaredL2).unwrap();
        for bad in [vec![2, 0], vec![1], vec![0, 0, 1]] {
            assert!(pq.decode(&bad).is_err());
            assert!(adc.score(&bad).is_err());
        }
    }

    #[test]
    fn full_byte_centroid_range_is_addressable() {
        let rows: Vec<_> = (0..256).map(|i| vec![i as f32]).collect();
        let pq = ProductQuantizer::fit(&rows, config(1, 256)).unwrap();
        let codes: BTreeSet<_> = rows.iter().map(|row| pq.encode(row).unwrap()[0]).collect();
        assert_eq!(codes.len(), 256);
        assert!(codes.contains(&u8::MAX));
    }

    const GRAPH: GraphConfig = GraphConfig {
        m: 6,
        ef_construction: 18,
    };

    #[test]
    fn graph_is_deterministic_multilayer_and_degree_bounded() {
        let rows = vectors(96, 12, 35);
        let norms: Vec<_> = rows.iter().map(|x| norm(x)).collect();
        let graph = Graph::build(&rows, &norms, GRAPH).unwrap();
        assert_eq!(graph, Graph::build(&rows, &norms, GRAPH).unwrap());
        assert_ne!(
            graph,
            Graph::build(
                &rows,
                &norms,
                GraphConfig {
                    ef_construction: 6,
                    ..GRAPH
                }
            )
            .unwrap()
        );
        assert_eq!(graph.shortcuts[0].len(), 7);
        for (i, layers) in graph.shortcuts.iter().enumerate() {
            for (l, links) in layers.iter().enumerate() {
                let stride = 1 << l;
                assert!(links.len() <= GRAPH.m - 2);
                assert!(links
                    .iter()
                    .all(|&j| j % stride == 0 && i.abs_diff(j) > stride));
                assert_eq!(links.iter().collect::<BTreeSet<_>>().len(), links.len());
            }
        }
    }

    #[test]
    fn brute_cosine_is_scale_invariant_with_stable_ties_and_zero_norms() {
        let rows = vec![vec![2., 0.], vec![1., 0.], vec![0., 0.], vec![-4., 3.]];
        let index = RecallIndex::build(&rows, GRAPH, config(1, 2)).unwrap();
        let results = index
            .search(&[3., 0.], 4, 0, SearchMode::BruteForce)
            .unwrap();
        assert_eq!(
            results.hits.iter().map(|h| h.id).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert_eq!(
            results.hits.iter().map(|h| h.score).collect::<Vec<_>>(),
            [1., 1., 0., -0.8]
        );
        for mode in [SearchMode::BruteForce, SearchMode::Exact, SearchMode::Sq8] {
            let zero = index.search(&[0., 0.], 1, 4, mode).unwrap();
            assert_eq!(zero.hits[0], Neighbor { id: 2, score: 1. });
        }
    }

    #[test]
    fn exhaustive_graph_matches_ground_truth_for_all_queries() {
        let rows = vectors(73, 8, 3);
        let queries = vectors(10, 8, 150);
        let index = RecallIndex::build(&rows, GRAPH, config(2, 5)).unwrap();
        let report = index
            .verify(&queries, 7, rows.len(), SearchMode::Exact)
            .unwrap();
        assert_eq!(
            report,
            index
                .verify(&queries, 7, 0, SearchMode::BruteForce)
                .unwrap()
        );
        assert_eq!(
            (report.recall_at_k, report.precision_at_k, report.mrr),
            (1., 1., 1.)
        );
        assert_eq!(report.distance_evaluations, rows.len() * queries.len());
        assert_eq!(report.compression_ratio, 1.);
        assert_eq!(report.mean_cosine_distortion, 0.);
        for q in &queries {
            assert_eq!(
                index
                    .search(q, 7, rows.len(), SearchMode::Exact)
                    .unwrap()
                    .hits,
                index.search(q, 7, 0, SearchMode::BruteForce).unwrap().hits
            );
        }
    }

    #[test]
    fn sq8_preserves_high_cosine_recall() {
        let rows = vectors(120, 16, 135);
        let queries = vectors(20, 16, 73);
        let index = RecallIndex::build(&rows, GRAPH, config(4, 8)).unwrap();
        let report = index
            .verify(&queries, 5, rows.len(), SearchMode::Sq8)
            .unwrap();
        assert!(report.recall_at_k >= 0.95);
        assert!(report.mrr >= 0.95);
        assert_eq!(report.compression_ratio, 4.);
        assert!(report.mean_cosine_distortion > 0. && report.mean_cosine_distortion < 0.0001);
        assert_eq!(report.recall_before_rerank, None);
    }

    #[test]
    fn exact_reranking_is_monotone_in_depth_for_fixed_pq_candidates() {
        let rows = vectors(80, 8, 767);
        let queries = vectors(12, 8, 42);
        let index = RecallIndex::build(&rows, GRAPH, config(2, 3)).unwrap();
        let baseline = index.verify(&queries, 4, 80, SearchMode::PqAdc).unwrap();
        assert!(baseline.recall_at_k < 1.);
        assert_eq!(baseline.compression_ratio, 16.);
        assert!(baseline.mean_cosine_distortion > 0.);
        let mut last = baseline.recall_at_k;
        for depth in [4, 5, 10, 25, 50, 80] {
            let report = index
                .verify(&queries, 4, 80, SearchMode::PqRerank { depth })
                .unwrap();
            assert_eq!(report.recall_before_rerank, Some(baseline.recall_at_k));
            assert!(report.recall_at_k >= last);
            assert_eq!(
                report.distance_evaluations,
                baseline.distance_evaluations + queries.len() * depth
            );
            last = report.recall_at_k;
        }
        assert_eq!(last, 1.);
    }

    #[test]
    fn exact_graph_recall_is_monotone_in_expansion_budget() {
        let rows = vectors(128, 12, 122);
        let queries = vectors(10, 12, 99);
        let index = RecallIndex::build(&rows, GRAPH, config(3, 5)).unwrap();
        let mut previous = index.verify(&queries, 3, 3, SearchMode::Exact).unwrap();
        assert!(previous.recall_at_k < 1.);
        assert!(previous.distance_evaluations < rows.len() * queries.len());
        for ef in [5, 8, 12, 23, 40, 64, 128] {
            let report = index.verify(&queries, 3, ef, SearchMode::Exact).unwrap();
            assert!(report.distance_evaluations >= previous.distance_evaluations);
            assert!(report.recall_at_k >= previous.recall_at_k);
            previous = report;
        }
        assert_eq!(previous.recall_at_k, 1.);
    }

    #[test]
    fn pq_ties_have_hand_computed_recall_precision_and_mrr() {
        let rows = vec![vec![-1., 0.], vec![1., 0.], vec![0., -1.], vec![1., 1.]];
        let queries = vec![vec![1., 0.], vec![0., -1.]];
        let index = RecallIndex::build(&rows, GRAPH, config(1, 1)).unwrap();
        // One centroid (0.25, 0) gives all documents the same cosine.
        // True sets {1,3} and {2,0} meet PQ order [0,1] at ranks 2 and 1.
        let result = index.search(&queries[0], 2, 4, SearchMode::PqAdc).unwrap();
        assert_eq!(result.hits[0].score, 1.);
        let report = index.verify(&queries, 2, 4, SearchMode::PqAdc).unwrap();
        assert_eq!(report.recall_at_k, 0.5);
        assert_eq!(report.precision_at_k, 0.5);
        assert_eq!(report.mrr, 0.75);
        let rerank = index
            .verify(&queries, 2, 4, SearchMode::PqRerank { depth: 4 })
            .unwrap();
        assert_eq!(rerank.recall_at_k, 1.);
        assert_eq!(rerank.mrr, 1.);
    }

    #[test]
    fn graph_rejects_bad_configurations_and_queries() {
        let rows = vectors(8, 2, 42);
        for graph in [
            GraphConfig { m: 1, ..GRAPH },
            GraphConfig {
                ef_construction: 4,
                ..GRAPH
            },
        ] {
            assert!(RecallIndex::build(&rows, graph, config(1, 1)).is_err());
        }
        let index = RecallIndex::build(&rows, GRAPH, config(1, 1)).unwrap();
        assert!(index.verify(&[], 2, 4, SearchMode::Exact).is_err());
        for bad in [vec![1.], vec![f32::NAN, 1.], vec![0., f32::INFINITY]] {
            assert!(index.search(&bad, 2, 4, SearchMode::Sq8).is_err());
        }
        for (k, ef, depth) in [(0, 4, 4), (2, 1, 2), (2, 4, 1), (2, 4, 6), (2, 10, 9)] {
            assert!(index
                .search(&rows[0], k, ef, SearchMode::PqRerank { depth })
                .is_err());
        }
    }

    #[test]
    fn z_scores_have_unit_population_variance_and_zero_mean() {
        let scores = [2., 4., 4., 4., 5., 5., 7., 9.];
        let z = z_score(&scores).unwrap();
        assert_eq!(z_score(&[5.; 4]).unwrap(), vec![0.; 4]);
        close(z.iter().sum(), 0.);
        close(z.iter().map(|v| v * v).sum::<f64>() / 8., 1.);
        close(z[0], -1.5);
        close(z[7], 2.);
    }

    #[test]
    fn min_max_handles_constants_and_extreme_ranges() {
        assert_eq!(min_max(&[-3., -2., 1.]).unwrap(), [0., 0.25, 1.]);
        assert_eq!(min_max(&[4.; 2]).unwrap(), [0., 0.]);
        assert_eq!(min_max(&[-f64::MAX, 0., f64::MAX]).unwrap(), [0., 0.5, 1.]);
        assert_eq!(z_score(&[-f64::MAX, f64::MAX]).unwrap(), [-1., 1.]);
    }

    #[test]
    fn platt_lowers_nll_and_solves_penalized_score_equations() {
        let samples = [
            (-4., true),
            (-2., true),
            (-1., false),
            (1., true),
            (2., false),
            (5., false),
        ];
        let options = PlattConfig {
            smooth_targets: false,
            l2: 0.3,
            ..PlattConfig::default()
        };
        let model = PlattModel::fit(&samples, options).unwrap();
        assert!(model.a < 0. && model.nll_after < model.nll_before);
        assert!(model.iterations > 0);
        let (mut ga, mut gb, mut nll) = (options.l2 * model.a, 0., 0.);
        for &(x, y) in &samples {
            let p = model.probability(x).unwrap();
            ga += (p - f64::from(y)) * x;
            gb += p - f64::from(y);
            nll -= if y { p.ln() } else { (1. - p).ln() };
        }
        close(ga, 0.);
        close(gb, 0.);
        close(nll / samples.len() as f64, model.nll_after);
        for x in [-1e6, -1., 0., 1., 1e6] {
            let p = model.probability(x).unwrap();
            assert!(0. < p && p < 1.);
        }
        // Close to the optimum a full Newton step may change the total
        // loss by less than one ulp. It must still converge.
        let mut rng = Rng(1234);
        for _ in 0..500 {
            let samples: Vec<_> = (0..=rng.index(200))
                .map(|_| (10. * rng.unit() - 4., rng.unit() < 0.3))
                .collect();
            let fit = PlattModel::fit(&samples, PlattConfig::default()).unwrap();
            assert!(fit.nll_after.is_finite());
        }
    }

    #[test]
    fn platt_smoothing_has_analytic_constant_score_solution() {
        let options = PlattConfig::default();
        let model = PlattModel::fit(&[(8., true), (8., true), (8., false)], options).unwrap();
        close(model.a, 0.);
        close(model.probability(8.).unwrap(), (2. * 0.75 + 1. / 3.) / 3.);
        let one_class = PlattModel::fit(&[(0., true); 3], options).unwrap();
        close(one_class.probability(0.).unwrap(), 0.8);
        let separable = [(-0.2, false), (-0.1, false), (0.1, true), (0.2, true)];
        let smooth = PlattModel::fit(&separable, options).unwrap();
        let hard = PlattModel::fit(
            &separable,
            PlattConfig {
                smooth_targets: false,
                ..options
            },
        )
        .unwrap();
        assert!(smooth.nll_after < smooth.nll_before);
        assert!(smooth.a > 0. && smooth.a < hard.a);
    }

    #[test]
    fn reject_invalid_calibration_samples_and_settings() {
        for scores in [vec![], vec![0., f64::NAN], vec![f64::INFINITY]] {
            assert!(min_max(&scores).is_err());
            assert!(z_score(&scores).is_err());
        }
        let params = PlattConfig::default();
        assert!(PlattModel::fit(&[], params).is_err());
        assert!(PlattModel::fit(&[(f64::NAN, false)], params).is_err());
        assert!(PlattModel::fit(
            &[(1., false)],
            PlattConfig {
                smooth_targets: false,
                ..params
            }
        )
        .is_err());
        for bad in [
            PlattConfig { l2: -1., ..params },
            PlattConfig {
                tolerance: f64::NAN,
                ..params
            },
            PlattConfig {
                max_iterations: 0,
                ..params
            },
        ] {
            assert!(PlattModel::fit(&[(1., true), (2., false)], bad).is_err());
        }
    }

    fn complementary() -> FusionQuery {
        FusionQuery {
            bm25: vec![1., 0., 0.55],
            dense: vec![0., 1., 0.55],
            cross_encoder: None,
            relevance: vec![0, 0, 3],
        }
    }

    #[test]
    fn convex_sweep_recovers_unique_interior_optimum() {
        let second = FusionQuery {
            bm25: vec![0., 55., 100.],
            dense: vec![10., 5.5, 0.],
            relevance: vec![0, 2, 0],
            cross_encoder: None,
        };
        let sweep = alpha_sweep(
            &[complementary(), second],
            10,
            Normalization::MinMax,
            Normalization::MinMax,
            None,
        )
        .unwrap();
        assert_eq!(sweep.table.len(), 11);
        assert_eq!((sweep.alpha_ndcg, sweep.alpha_mrr), (0.5, 0.5));
        assert_eq!(
            sweep.table[5],
            SweepPoint {
                alpha: 0.5,
                ndcg_at_10: 1.,
                mrr: 1.
            }
        );
        for (i, point) in sweep.table.iter().enumerate() {
            close(point.alpha, i as f64 / 10.);
            if i != 5 {
                close(point.ndcg_at_10, 1. / 3_f64.log2());
                close(point.mrr, 0.5);
            }
        }
        for gain in [sweep.over_bm25, sweep.over_dense] {
            close(gain.ndcg_at_10, 1. - 1. / 3_f64.log2());
            close(gain.mrr, 0.5);
        }
    }

    #[test]
    fn sweep_uses_exponential_gain_top_ten_cutoff_and_full_mrr() {
        let mut query = FusionQuery {
            bm25: vec![0.; 11],
            dense: vec![0.; 11],
            relevance: vec![0; 11],
            cross_encoder: None,
        };
        query.relevance[10] = 3;
        let mut graded = query.clone();
        graded.relevance[1] = 1;
        let sweep = alpha_sweep(
            &[query, graded],
            2,
            Normalization::Raw,
            Normalization::Raw,
            None,
        )
        .unwrap();
        let discount = 1. / 3_f64.log2();
        close(sweep.table[0].ndcg_at_10, 0.5 * discount / (7. + discount));
        close(sweep.table[0].mrr, (0.5 + 1. / 11.) / 2.);
        assert_eq!((sweep.alpha_ndcg, sweep.alpha_mrr), (0., 0.));
    }

    #[test]
    fn cross_encoder_only_promotes_selected_candidates_and_respects_beta() {
        let query = FusionQuery {
            bm25: vec![0.9, 0.6, 0.1],
            dense: vec![0.9, 0.6, 0.1],
            cross_encoder: Some(vec![0., 1., 100.]),
            relevance: vec![0, 3, 0],
        };
        let run = |rerank_k, beta| {
            alpha_sweep(
                std::slice::from_ref(&query),
                2,
                Normalization::Raw,
                Normalization::Raw,
                Some(RerankConfig {
                    rerank_k,
                    beta,
                    normalization: Normalization::MinMax,
                }),
            )
            .unwrap()
            .table[0]
        };
        let base = run(1, 1.);
        assert_eq!(run(2, 0.), base);
        assert_eq!(run(2, 0.1), base);
        let lifted = run(2, 0.5);
        assert!(lifted.ndcg_at_10 > base.ndcg_at_10 && lifted.mrr > base.mrr);
        assert_eq!((lifted.ndcg_at_10, lifted.mrr), (1., 1.));
        assert_eq!(run(3, 1.), base);
    }

    #[test]
    fn sweep_rejects_misaligned_and_nonfinite_data() {
        let raw = Normalization::Raw;
        let run = |q, steps, rerank| alpha_sweep(&[q], steps, raw, raw, rerank);
        let config = RerankConfig {
            rerank_k: 2,
            beta: 1.,
            normalization: raw,
        };
        assert!(alpha_sweep(&[], 3, raw, raw, None).is_err());
        assert!(run(complementary(), 0, None).is_err());
        assert!(run(complementary(), usize::MAX, None).is_err());
        assert!(run(complementary(), 1, Some(config)).is_err());
        let mut q = complementary();
        q.cross_encoder = Some(vec![0.; 3]);
        assert!(run(
            q.clone(),
            1,
            Some(RerankConfig {
                beta: f64::NAN,
                ..config
            })
        )
        .is_err());
        q.dense.pop();
        assert!(run(q, 1, None).is_err());
        let mut q = complementary();
        q.bm25[1] = f64::INFINITY;
        assert!(run(q, 1, None).is_err());
    }

    #[test]
    fn fitted_calibrator_can_reverse_a_channel_in_the_sweep() {
        let platt = PlattModel::fit(&[(1., false), (-1., true)], PlattConfig::default()).unwrap();
        let query = FusionQuery {
            bm25: vec![1., 1.],
            dense: vec![1., -1.],
            relevance: vec![0, 1],
            cross_encoder: None,
        };
        let sweep = alpha_sweep(
            &[query],
            2,
            Normalization::ZScore,
            Normalization::Platt(platt),
            None,
        )
        .unwrap();
        assert_eq!(sweep.table[0].mrr, 0.5);
        assert_eq!(sweep.table[2].mrr, 1.);
        assert_eq!(sweep.alpha_mrr, 0.5);
    }

    fn point(id: &str, latency_us: u64, recall_at_k: f64, memory_bytes: u64) -> OperatingPoint {
        OperatingPoint {
            config_id: id.into(),
            latency_us,
            recall_at_k,
            memory_bytes,
            qps_estimate: 1e6 / latency_us as f64,
        }
    }

    fn benchmark() -> Vec<OperatingPoint> {
        vec![
            point("exact", 90, 1., 400),
            point("small", 30, 0.45, 80),
            point("pq", 20, 0.5, 100),
            point("sq", 50, 0.8, 200),
            point("slow", 70, 0.8, 250),
        ]
    }

    fn ids<'a>(frontier: &ParetoFrontier<'a>) -> Vec<&'a str> {
        frontier
            .points
            .iter()
            .map(|p| p.config_id.as_str())
            .collect()
    }

    #[test]
    fn exact_frontier_has_strict_witnesses_and_margins() {
        let all = benchmark();
        let f = ParetoFrontier::compute(&all, false, 100).unwrap();
        assert_eq!(ids(&f), ["pq", "sq", "exact"]);
        assert_eq!(f.margins.len(), 2);
        let m = &f.margins[0];
        assert_eq!((m.dominated, m.witness), ("small", "pq"));
        assert_eq!(m.latency_saved_us, 10);
        close(m.recall_gain, 0.05);
        assert_eq!(m.memory_saved_bytes, None);
        assert_eq!(f.margins[1].witness, "sq");
        assert_eq!(f.margins[1].recall_gain, 0.);
        for p in &f.points {
            assert!(!all.iter().any(|q| q.dominates(p, false)));
        }
        f.verify(&all).unwrap();
    }

    #[test]
    fn memory_objective_preserves_tradeoffs_and_identical_points() {
        let mut all = benchmark();
        all.push(point("twin", 20, 0.5, 100));
        all.push(point("larger", 20, 0.5, 101));
        let f = ParetoFrontier::compute(&all, true, 100).unwrap();
        assert_eq!(ids(&f), ["pq", "twin", "small", "sq", "exact"]);
        assert_eq!(f.margins[0].memory_saved_bytes, Some(50));
        assert_eq!(f.margins[1].memory_saved_bytes, Some(1));
        assert_eq!(f.margins[1].latency_saved_us, 0);
        let two = ParetoFrontier::compute(&all, false, 100).unwrap();
        assert_eq!(ids(&two), ["pq", "twin", "larger", "sq", "exact"]);
        close(f.normalized_aupc, two.normalized_aupc);
    }

    #[test]
    fn normalized_hypervolume_is_step_area_and_monotone() {
        let mut all = benchmark();
        let area = |points: &[OperatingPoint]| {
            ParetoFrontier::compute(points, false, 100)
                .unwrap()
                .normalized_aupc
        };
        // Best recall is 0.5 for 30 us, 0.8 for 40 us and 1 for 10 us.
        let base = area(&all);
        close(base, 0.57);
        all.push(point("dominated", 99, 0.4, 100));
        close(area(&all), base);
        all.push(point("rerank", 40, 0.7, 150));
        close(area(&all), base + 0.02);
        let mut previous = 0.;
        for n in 1..=all.len() {
            let current = area(&all[..n]);
            assert!((previous..=1.).contains(&current));
            previous = current;
        }
    }

    #[test]
    fn sla_and_recall_selectors_are_inclusive_and_can_be_infeasible() {
        let mut all = benchmark();
        all.remove(0);
        let f = ParetoFrontier::compute(&all, true, 100).unwrap();
        assert_eq!(f.best_under_latency(19), None);
        assert_eq!(f.best_under_latency(30).unwrap().config_id, "pq");
        assert_eq!(f.best_under_latency(50).unwrap().config_id, "sq");
        assert_eq!(f.fastest_at_recall(0.5).unwrap().unwrap().config_id, "pq");
        assert_eq!(f.fastest_at_recall(0.8).unwrap().unwrap().config_id, "sq");
        assert_eq!(f.fastest_at_recall(0.81).unwrap(), None);
        assert!(f.fastest_at_recall(f64::NAN).is_err());
    }

    #[test]
    fn frontier_rejects_bad_reference_duplicate_ids_and_invalid_metrics() {
        assert!(ParetoFrontier::compute(&[], true, 100).is_err());
        assert!(ParetoFrontier::compute(&benchmark(), false, 89).is_err());
        assert!(ParetoFrontier::compute(&benchmark(), false, 0).is_err());
        let mut all = benchmark();
        all.push(point("pq", 10, 0.3, 5));
        assert!(ParetoFrontier::compute(&all, false, 100).is_err());
        for recall in [f64::NAN, f64::INFINITY, -0.5, 1.1] {
            assert!(ParetoFrontier::compute(&[point("bad", 10, recall, 10)], true, 100).is_err());
        }
        let mut p = point("bad", 1, 0., 1);
        p.qps_estimate = f64::INFINITY;
        assert!(ParetoFrontier::compute(&[p], false, 100).is_err());
    }

    #[test]
    fn frontier_verification_detects_corrupted_certificates() {
        let all = benchmark();
        let fresh = || ParetoFrontier::compute(&all, false, 100).unwrap();
        let mut f = fresh();
        f.margins[0].latency_saved_us += 1;
        assert!(f.verify(&all).is_err());
        let mut f = fresh();
        f.margins.pop();
        assert!(f.verify(&all).is_err());
        let mut f = fresh();
        f.points.push(&all[1]);
        assert!(f.verify(&all).is_err());
        let mut f = fresh();
        f.normalized_aupc = 0.;
        assert!(f.verify(&all).is_err());
    }
}
