// SPDX-License-Identifier: Apache-2.0
//! ColBERTv2 late interaction, residual compression and two-stage PLAID search.
//! Each row is one token. Document IDs are corpus offsets. Coordinates are
//! f32, with f64 accumulation for dot products, distances and error bounds.
//! MaxSim ties favor the first document token, ranking ties the lowest ID.
//! An optional L2 normalization step leaves zero vectors unchanged.

use crate::hybrid_rank_verify::{mrr_at_k, ndcg_at_k, recall_at_k, Judgments};
use std::borrow::Cow;

type Check<T> = Result<T, &'static str>;
pub type DocId = usize;
pub type MultiVector = Vec<Vec<f32>>;

fn dimension(rows: &[Vec<f32>]) -> Check<usize> {
    let dim = rows.first().ok_or("expected at least one token")?.len();
    if dim == 0
        || rows
            .iter()
            .any(|row| row.len() != dim || !row.iter().all(|v| v.is_finite()))
    {
        return Err("expected finite tokens of the same nonzero dimension");
    }
    Ok(dim)
}

fn dot(x: &[f32], y: &[f32]) -> f64 {
    x.iter()
        .zip(y)
        .map(|(&a, &b)| f64::from(a) * f64::from(b))
        .sum()
}

fn normalize(row: &mut [f32]) {
    let norm = dot(row, row).sqrt();
    if norm != 0. {
        for v in row {
            *v = (f64::from(*v) / norm) as f32;
        }
    }
}

fn prepare(rows: &[Vec<f32>], dim: usize, l2_normalize: bool) -> Check<Cow<'_, [Vec<f32>]>> {
    if dimension(rows)? != dim {
        return Err("token dimension mismatch");
    }
    let mut tokens = Cow::Borrowed(rows);
    if l2_normalize {
        for token in tokens.to_mut() {
            normalize(token);
        }
    }
    Ok(tokens)
}

struct Query<'a> {
    tokens: Cow<'a, [Vec<f32>]>,
    weights: Option<&'a [f64]>,
}

impl<'a> Query<'a> {
    fn new(rows: &'a [Vec<f32>], weights: Option<&'a [f64]>, l2_normalize: bool) -> Check<Self> {
        if weights.is_some_and(|w| w.len() != rows.len() || !w.iter().all(|x| x.is_finite())) {
            return Err("expected one finite weight per query token");
        }
        let tokens = prepare(rows, rows.first().map_or(0, Vec::len), l2_normalize)?;
        Ok(Self { tokens, weights })
    }

    fn dim(&self) -> usize {
        self.tokens[0].len()
    }

    fn weight(&self, i: usize) -> f64 {
        self.weights.map_or(1., |w| w[i])
    }

    // Only the attribution and certificate APIs need to materialize alignments.
    fn score(&self, doc: &[Vec<f32>], mut align: impl FnMut(usize, usize, f64)) -> Check<f64> {
        let mut total = 0.;
        for (i, q) in self.tokens.iter().enumerate() {
            let mut best = f64::NEG_INFINITY;
            let mut winner = 0;
            for (j, d) in doc.iter().enumerate() {
                let sim = dot(q, d);
                if sim > best {
                    best = sim;
                    winner = j;
                }
            }
            align(i, winner, best);
            total += self.weight(i) * best;
        }
        checked_score(total)
    }

    fn attributed(&self, doc: &[Vec<f32>]) -> Check<MaxSimResult> {
        let mut alignments = Vec::with_capacity(self.tokens.len());
        let score = self.score(doc, |i, j, sim| alignments.push((i, j, sim)))?;
        Ok(MaxSimResult { score, alignments })
    }
}

fn checked_score(score: f64) -> Check<f64> {
    score.is_finite().then_some(score).ok_or("score overflow")
}

#[derive(Debug, Clone, PartialEq)]
pub struct MaxSimResult {
    pub score: f64,
    /// (query token, winning document token, unweighted dot product).
    pub alignments: Vec<(usize, usize, f64)>,
}

/// Sum the weighted maxima. Even a negative weight applies *after* taking
/// the maximum. Normalization, when enabled, applies to both inputs.
pub fn maxsim(
    query: &[Vec<f32>],
    document: &[Vec<f32>],
    weights: Option<&[f64]>,
    l2_normalize: bool,
) -> Check<MaxSimResult> {
    let q = Query::new(query, weights, l2_normalize)?;
    q.attributed(&prepare(document, q.dim(), l2_normalize)?)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub doc_id: DocId,
    pub score: f64,
}

fn retain_top(hits: &mut Vec<Hit>, k: usize) {
    // All scores are finite. Treat signed zeros as equal.
    let order = |a: &Hit, b: &Hit| {
        b.score
            .partial_cmp(&a.score)
            .unwrap()
            .then(a.doc_id.cmp(&b.doc_id))
    };
    if hits.len() > k {
        hits.select_nth_unstable_by(k, order);
        hits.truncate(k);
    }
    hits.sort_unstable_by(order);
}

/// Exhaustively score every passage, validating the entire corpus even for k=0.
pub fn brute_force_top_k(
    query: &[Vec<f32>],
    documents: &[MultiVector],
    weights: Option<&[f64]>,
    l2_normalize: bool,
    k: usize,
) -> Check<Vec<Hit>> {
    let q = Query::new(query, weights, l2_normalize)?;
    let mut hits = Vec::with_capacity(documents.len());
    for (doc_id, rows) in documents.iter().enumerate() {
        let doc = prepare(rows, q.dim(), l2_normalize)?;
        let score = q.score(&doc, |_, _, _| {})?;
        hits.push(Hit { doc_id, score });
    }
    retain_top(&mut hits, k);
    Ok(hits)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KMeansConfig {
    pub centroids: usize,
    pub seed: u64,
    pub max_iterations: usize,
    /// Stop when no centroid moves more than this Euclidean distance.
    pub tolerance: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct KMeansStats {
    /// Sum of squared distances to the nearest center, first at initialization
    /// and then after each Lloyd update, including the returned codebook.
    pub inertia_history: Vec<f64>,
    pub empty_reseeds: usize,
    pub converged: bool,
}

// SplitMix64. Rejection sampling avoids bias when n does not divide 2^64.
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

fn squared_distance(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Centroids {
    rows: MultiVector,
}

impl Centroids {
    pub fn new(rows: MultiVector) -> Check<Self> {
        dimension(&rows)?;
        if rows.len() > u32::MAX as usize {
            return Err("too many centroids");
        }
        Ok(Self { rows })
    }

    pub fn rows(&self) -> &[Vec<f32>] {
        &self.rows
    }

    pub fn dim(&self) -> usize {
        self.rows[0].len()
    }

    fn nearest(&self, row: &[f32]) -> (usize, f64) {
        self.rows
            .iter()
            .enumerate()
            .map(|(i, c)| (i, squared_distance(row, c)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap()
    }

    /// Seed with k-means++ and fit by Lloyd updates. Equal distances favor
    /// lower IDs. Duplicate samples may leave redundant centers at convergence.
    pub fn train(samples: &[Vec<f32>], config: KMeansConfig) -> Check<(Self, KMeansStats)> {
        let dim = dimension(samples)?;
        let k = config.centroids;
        if !(1..=samples.len()).contains(&k)
            || k > u32::MAX as usize
            || config.max_iterations == 0
            || !config.tolerance.is_finite()
            || config.tolerance < 0.
        {
            return Err("invalid k-means configuration");
        }

        let mut rng = Rng(config.seed);
        let mut rows = Vec::with_capacity(k);
        let mut assignments = vec![(0, f64::INFINITY); samples.len()];
        let mut next = rng.index(samples.len());
        while rows.len() < k {
            let center = &samples[next];
            for (nearest, row) in assignments.iter_mut().zip(samples) {
                let d = squared_distance(row, center);
                if d < nearest.1 {
                    *nearest = (rows.len(), d);
                }
            }
            rows.push(center.clone());
            if rows.len() == k {
                break;
            }
            let total: f64 = assignments.iter().map(|a| a.1).sum();
            if total == 0. {
                // All distinct rows are represented. Preserve the requested size.
                rows.resize(k, center.clone());
                break;
            }
            // Sample proportionally to squared error. Rounding can leave a
            // tiny positive remainder even after the last nonzero interval.
            let mut draw = rng.unit() * total;
            next = assignments
                .iter()
                .position(|&(_, d)| {
                    draw -= d;
                    draw < 0.
                })
                .unwrap_or_else(|| assignments.iter().rposition(|a| a.1 > 0.).unwrap());
        }

        let mut book = Self { rows };
        let mut stats = KMeansStats::default();
        stats
            .inertia_history
            .push(assignments.iter().map(|a| a.1).sum());
        for _ in 0..config.max_iterations {
            let mut sums = vec![vec![0_f64; dim]; k];
            let mut counts = vec![0_usize; k];
            for (&(id, _), row) in assignments.iter().zip(samples) {
                counts[id] += 1;
                for (sum, &x) in sums[id].iter_mut().zip(row) {
                    *sum += f64::from(x);
                }
            }
            let mut max_shift = 0_f64;
            for ((center, sum), count) in book.rows.iter_mut().zip(sums).zip(counts) {
                let replacement = if count == 0 {
                    // Distinct high-error sample indices, even if tied at zero.
                    let (i, (_, error)) = assignments
                        .iter_mut()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| a.1.total_cmp(&b.1))
                        .unwrap();
                    *error = -1.;
                    stats.empty_reseeds += 1;
                    samples[i].clone()
                } else {
                    sum.into_iter().map(|x| (x / count as f64) as f32).collect()
                };
                max_shift = max_shift.max(squared_distance(center, &replacement));
                *center = replacement;
            }
            let mut inertia = 0.;
            for (nearest, row) in assignments.iter_mut().zip(samples) {
                *nearest = book.nearest(row);
                inertia += nearest.1;
            }
            stats.inertia_history.push(inertia);
            if max_shift.sqrt() <= config.tolerance {
                stats.converged = true;
                break;
            }
        }
        Ok((book, stats))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidualBits {
    Two,
    Four,
}

impl ResidualBits {
    fn width(self) -> usize {
        match self {
            Self::Two => 2,
            Self::Four => 4,
        }
    }

    fn stride(self, dim: usize) -> usize {
        dim.div_ceil(8 / self.width())
    }

    // Low dimension first, low bits first. Each token starts on a new byte.
    fn pack(self, codes: &[u8], output: &mut Vec<u8>) {
        let width = self.width();
        for group in codes.chunks(8 / width) {
            let mut byte = 0;
            for (i, &code) in group.iter().enumerate() {
                byte |= code << (i * width);
            }
            output.push(byte);
        }
    }

    fn code(self, bytes: &[u8], dim: usize) -> usize {
        let width = self.width();
        let byte = bytes[dim / (8 / width)];
        usize::from(byte >> ((dim % (8 / width)) * width)) & ((1 << width) - 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Calibration {
    Uniform,
    Quantile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedPassage {
    centroid_ids: Vec<u32>,
    packed: Vec<u8>,
    dim: usize,
    bits: ResidualBits,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressionStats {
    pub original_bytes: usize,
    pub payload_bytes: usize,
    pub bytes_per_vector: f64,
    pub compression_ratio: f64,
}

impl CompressedPassage {
    pub fn centroid_ids(&self) -> &[u32] {
        &self.centroid_ids
    }

    pub fn packed_residuals(&self) -> &[u8] {
        &self.packed
    }

    /// Payload includes a u32 centroid ID and byte-aligned residuals per
    /// token. Excludes allocator overhead, shared tables and optional originals.
    pub fn stats(&self) -> CompressionStats {
        let count = self.centroid_ids.len();
        let original_bytes = count * self.dim * size_of::<f32>();
        let payload_bytes = self.packed.len() + count * size_of::<u32>();
        CompressionStats {
            original_bytes,
            payload_bytes,
            bytes_per_vector: payload_bytes as f64 / count as f64,
            compression_ratio: original_bytes as f64 / payload_bytes as f64,
        }
    }

    fn tokens(&self) -> impl Iterator<Item = (usize, &[u8])> {
        self.centroid_ids
            .iter()
            .map(|&id| id as usize)
            .zip(self.packed.chunks_exact(self.bits.stride(self.dim)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReconstructionError {
    pub linf: f64,
    pub l2: f64,
    /// Maximum and Euclidean norm of the ideal per-coordinate half-widths.
    pub linf_half_width: f64,
    pub l2_half_width: f64,
    /// The same bounds accounting for floating point reconstruction.
    pub linf_bound: f64,
    pub l2_bound: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResidualCodec {
    centroids: Centroids,
    bits: ResidualBits,
    edges: Vec<Vec<f64>>,
}

impl ResidualCodec {
    /// Calibrate each residual dimension separately. Empirical quantiles
    /// interpolate adjacent order statistics. Both modes include the extrema.
    pub fn fit(
        centroids: Centroids,
        samples: &[Vec<f32>],
        bits: ResidualBits,
        calibration: Calibration,
    ) -> Check<Self> {
        if dimension(samples)? != centroids.dim() {
            return Err("calibration dimension mismatch");
        }
        let mut columns = match calibration {
            Calibration::Uniform => vec![vec![f64::INFINITY, f64::NEG_INFINITY]; centroids.dim()],
            Calibration::Quantile => vec![Vec::new(); centroids.dim()],
        };
        for row in samples {
            let (id, _) = centroids.nearest(row);
            for ((values, &x), &c) in columns.iter_mut().zip(row).zip(&centroids.rows[id]) {
                let residual = f64::from(x) - f64::from(c);
                match calibration {
                    Calibration::Uniform => {
                        values[0] = values[0].min(residual);
                        values[1] = values[1].max(residual);
                    }
                    Calibration::Quantile => values.push(residual),
                }
            }
        }
        let levels = 1 << bits.width();
        let edges = columns
            .into_iter()
            .map(|mut values| {
                if calibration == Calibration::Quantile {
                    values.sort_unstable_by(f64::total_cmp);
                }
                let last = values.len() - 1;
                (0..=levels)
                    .map(|i| {
                        let rank = i as f64 / levels as f64 * last as f64;
                        let lo = values[rank.floor() as usize];
                        let hi = values[rank.ceil() as usize];
                        (lo + rank.fract() * (hi - lo)).clamp(lo, hi)
                    })
                    .collect()
            })
            .collect();
        Ok(Self {
            centroids,
            bits,
            edges,
        })
    }

    pub fn centroids(&self) -> &Centroids {
        &self.centroids
    }

    pub fn bits(&self) -> ResidualBits {
        self.bits
    }

    pub fn bucket_edges(&self) -> &[Vec<f64>] {
        &self.edges
    }

    /// Calibrate on all passages to be encoded. Reject out-of-range values
    /// because saturation would invalidate the bucket half-width guarantee.
    pub fn encode(&self, rows: &[Vec<f32>]) -> Check<CompressedPassage> {
        let dim = self.centroids.dim();
        if dimension(rows)? != dim {
            return Err("encoding dimension mismatch");
        }
        let mut centroid_ids = Vec::with_capacity(rows.len());
        let mut packed = Vec::with_capacity(rows.len() * self.bits.stride(dim));
        let mut codes = vec![0; dim];
        for row in rows {
            let (id, _) = self.centroids.nearest(row);
            centroid_ids.push(id as u32);
            for (i, &x) in row.iter().enumerate() {
                let r = f64::from(x) - f64::from(self.centroids.rows[id][i]);
                let edges = &self.edges[i];
                let last = edges.len() - 1;
                if r < edges[0] || r > edges[last] {
                    return Err("residual outside calibrated range");
                }
                // On repeated quantiles prefer a zero-width bucket.
                let mut code = edges[1..last].partition_point(|&e| e < r);
                if code + 1 < last && edges[code + 1] == r && edges[code + 2] == r {
                    code += 1;
                }
                codes[i] = code as u8;
            }
            self.bits.pack(&codes, &mut packed);
        }
        Ok(CompressedPassage {
            centroid_ids,
            packed,
            dim,
            bits: self.bits,
        })
    }

    fn bucket(&self, packed: &[u8], i: usize) -> (f64, f64) {
        let code = self.bits.code(packed, i);
        (self.edges[i][code], self.edges[i][code + 1])
    }

    /// Decode with the same codebook and calibration used for encoding.
    pub fn decode(&self, passage: &CompressedPassage) -> Check<MultiVector> {
        if self.bits != passage.bits || self.centroids.dim() != passage.dim {
            return Err("incompatible residual layout");
        }
        let mut rows = Vec::with_capacity(passage.centroid_ids.len());
        for (id, packed) in passage.tokens() {
            let center = self.centroids.rows.get(id).ok_or("invalid centroid ID")?;
            rows.push(
                center
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| {
                        let (lo, hi) = self.bucket(packed, i);
                        // A midpoint calibrated on a different centroid can exceed
                        // the finite f32 range even when both input rows were finite.
                        (f64::from(c) + (lo + hi) * 0.5).clamp(f32::MIN.into(), f32::MAX.into())
                            as f32
                    })
                    .collect(),
            );
        }
        Ok(rows)
    }

    /// For an exact midpoint, each error is at most (hi - lo)/2. To include
    /// rounding, enclose the original coordinate by adding the center to the
    /// two outward-rounded endpoints, then bound its distance to the actual
    /// f32 decoder output by the farther endpoint.
    pub fn reconstruction_errors(
        &self,
        original: &[Vec<f32>],
        passage: &CompressedPassage,
    ) -> Check<Vec<ReconstructionError>> {
        if dimension(original)? != passage.dim || original.len() != passage.centroid_ids.len() {
            return Err("original passage shape mismatch");
        }
        let decoded = self.decode(passage)?;
        let mut result = Vec::with_capacity(original.len());
        for ((x, y), (id, packed)) in original.iter().zip(decoded).zip(passage.tokens()) {
            let mut maxima = [0_f64; 3];
            let mut squares = [0_f64; 3];
            for (i, (&a, b)) in x.iter().zip(y).enumerate() {
                let c = f64::from(self.centroids.rows[id][i]);
                let (lo, hi) = self.bucket(packed, i);
                let a = f64::from(a);
                let b = f64::from(b);
                if !(lo..=hi).contains(&(a - c)) {
                    return Err("original token outside encoded bucket");
                }
                let lower = (c + lo.next_down()).next_down();
                let upper = (c + hi.next_up()).next_up();
                let radius = (b - lower).max(upper - b);
                for (j, e) in [(a - b).abs(), (hi - lo) * 0.5, radius]
                    .into_iter()
                    .enumerate()
                {
                    maxima[j] = maxima[j].max(e);
                    squares[j] += e * e;
                }
            }
            result.push(ReconstructionError {
                linf: maxima[0],
                l2: squares[0].sqrt(),
                linf_half_width: maxima[1],
                l2_half_width: squares[1].sqrt(),
                linf_bound: maxima[2],
                l2_bound: squares[2].sqrt(),
            });
        }
        Ok(result)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaxSimCertificate {
    pub exact_score: f64,
    pub reconstructed_score: f64,
    pub absolute_error: f64,
    pub max_token_l2: f64,
    pub bound: f64,
    pub aligned_bound: f64,
    /// Separate allowance for f64 evaluation of scores and norms. The two
    /// mathematical bounds above do not include this allowance.
    pub roundoff: f64,
}

impl MaxSimCertificate {
    pub fn verified(&self) -> bool {
        self.absolute_error <= self.aligned_bound + self.roundoff
            && self.aligned_bound <= self.bound
    }
}

/// Certify a pair with corresponding document tokens. Let a and b maximize
/// q_i dot d_j before and after reconstruction respectively, and e_j be the
/// original minus the reconstructed token. By optimality of a and b,
///
/// `q_i dot e_b <= max_j(q_i dot d_j) - max_j(q_i dot decoded_j) <= q_i dot e_a`.
///
/// Cauchy-Schwarz bounds the absolute difference by
/// `||q_i||_2 max(||e_a||_2, ||e_b||_2)`. Multiply by |w_i| and sum using
/// the triangle inequality for the aligned bound. Replacing both error norms
/// by the largest over *all* document tokens gives the global bound.
/// If requested, normalization precedes both scoring and error measurement.
pub fn maxsim_error_certificate(
    query: &[Vec<f32>],
    original: &[Vec<f32>],
    reconstructed: &[Vec<f32>],
    weights: Option<&[f64]>,
    l2_normalize: bool,
) -> Check<MaxSimCertificate> {
    let q = Query::new(query, weights, l2_normalize)?;
    let doc = prepare(original, q.dim(), l2_normalize)?;
    let decoded = prepare(reconstructed, q.dim(), l2_normalize)?;
    q.certificate(&doc, &decoded)
}

impl Query<'_> {
    fn certificate(&self, doc: &[Vec<f32>], decoded: &[Vec<f32>]) -> Check<MaxSimCertificate> {
        if doc.len() != decoded.len() {
            return Err("token counts differ");
        }
        let exact = self.attributed(doc)?;
        let approx = self.attributed(decoded)?;
        let errors: Vec<_> = doc
            .iter()
            .zip(decoded)
            .map(|(x, y)| squared_distance(x, y).sqrt())
            .collect();
        let max_token_l2 = errors.iter().copied().fold(0., f64::max);
        let mut bound = 0.;
        let mut aligned_bound = 0.;
        // Allow for d dot terms, n weighted additions and the norm arithmetic.
        let eps = 2. * f64::EPSILON * (self.dim() + self.tokens.len() + 10) as f64;
        let mut roundoff = 0.;
        for ((i, a, _), (_, b, _)) in exact.alignments.into_iter().zip(approx.alignments) {
            let row = &self.tokens[i];
            let norm = dot(row, row).sqrt();
            let weight = self.weight(i).abs();
            bound += weight * (norm * max_token_l2);
            aligned_bound += weight * (norm * errors[a].max(errors[b]));
            // Even when scores nearly cancel, rounding scales with the sum
            // of absolute products at the two possible winning positions.
            let magnitude = |j: usize| {
                row.iter()
                    .zip(&doc[j])
                    .zip(&decoded[j])
                    .map(|((&x, &y), &z)| {
                        f64::from(x).abs() * (f64::from(y).abs() + f64::from(z).abs())
                    })
                    .sum::<f64>()
            };
            let scale = magnitude(a).max(magnitude(b));
            if weight > 0. && scale > 0. && max_token_l2 > 0. {
                // The relative error model alone misses subnormal weighted
                // products. Include an absolute allowance for both scores.
                roundoff += weight * (scale * eps) + 4. * f64::from_bits(1);
            }
        }
        Ok(MaxSimCertificate {
            exact_score: exact.score,
            reconstructed_score: approx.score,
            absolute_error: checked_score((exact.score - approx.score).abs())?,
            max_token_l2,
            bound: checked_score(bound)?,
            aligned_bound: checked_score(aligned_bound)?,
            roundoff: checked_score(roundoff)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaidConfig {
    pub kmeans: KMeansConfig,
    pub bits: ResidualBits,
    pub calibration: Calibration,
    pub l2_normalize: bool,
    pub keep_exact: bool,
}

/// Search budgets are caps, so oversized budgets are harmless. The default
/// probes every centroid and scores every decompressed passage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaidParams {
    pub n_probe: usize,
    /// Drop a centroid in stage one if every query dot product is below t_cs.
    pub t_cs: f64,
    pub n_cand1: usize,
    pub n_cand2: usize,
}

impl Default for PlaidParams {
    fn default() -> Self {
        Self {
            n_probe: usize::MAX,
            t_cs: f64::MIN,
            n_cand1: usize::MAX,
            n_cand2: usize::MAX,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PruningStats {
    pub total_docs: usize,
    /// Distinct documents in the probed lists, before thresholding.
    pub gathered_docs: usize,
    /// Survivors after thresholded centroid scoring and the first cap.
    pub stage1_candidates: usize,
    /// Survivors after full centroid scoring and the second cap.
    pub stage2_candidates: usize,
    pub decompressed_docs: usize,
    /// Fraction of the corpus spared decompression.
    pub pruning_ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    pub stats: PruningStats,
}

#[derive(Debug, Clone)]
pub struct PlaidIndex {
    codec: ResidualCodec,
    postings: Vec<Vec<DocId>>,
    unique: Vec<Vec<usize>>,
    passages: Vec<CompressedPassage>,
    exact: Option<Vec<MultiVector>>,
    l2_normalize: bool,
}

impl PlaidIndex {
    /// Train and calibrate on every document token. Normalize once before
    /// compression. Decoded vectors are scored as stored, without rescaling.
    pub fn build(documents: &[MultiVector], config: PlaidConfig) -> Check<Self> {
        let mut samples: MultiVector = documents.iter().flatten().cloned().collect();
        if config.l2_normalize {
            for row in &mut samples {
                normalize(row);
            }
        }
        let (book, _) = Centroids::train(&samples, config.kmeans)?;
        let codec = ResidualCodec::fit(book, &samples, config.bits, config.calibration)?;
        drop(samples);
        Self::new(codec, documents, config.l2_normalize, config.keep_exact)
    }

    /// Use a pre-trained codec calibrated in the same normalization mode.
    pub fn new(
        codec: ResidualCodec,
        documents: &[MultiVector],
        l2_normalize: bool,
        keep_exact: bool,
    ) -> Check<Self> {
        if documents.is_empty() {
            return Err("empty PLAID corpus");
        }
        let mut postings = vec![Vec::new(); codec.centroids.rows.len()];
        let mut unique = Vec::with_capacity(documents.len());
        let mut passages = Vec::with_capacity(documents.len());
        let mut exact = keep_exact.then(|| Vec::with_capacity(documents.len()));
        for (doc_id, rows) in documents.iter().enumerate() {
            let doc = prepare(rows, codec.centroids.dim(), l2_normalize)?;
            let passage = codec.encode(&doc)?;
            let mut ids: Vec<_> = passage.centroid_ids.iter().map(|&id| id as usize).collect();
            ids.sort_unstable();
            ids.dedup();
            for &id in &ids {
                postings[id].push(doc_id);
            }
            unique.push(ids);
            passages.push(passage);
            if let Some(originals) = &mut exact {
                originals.push(doc.into_owned());
            }
        }
        Ok(Self {
            codec,
            postings,
            unique,
            passages,
            exact,
            l2_normalize,
        })
    }

    pub fn codec(&self) -> &ResidualCodec {
        &self.codec
    }

    pub fn doc_count(&self) -> usize {
        self.passages.len()
    }

    pub fn posting_list(&self, centroid_id: usize) -> Option<&[DocId]> {
        self.postings.get(centroid_id).map(Vec::as_slice)
    }

    pub fn unique_centroids(&self, doc_id: DocId) -> Option<&[usize]> {
        self.unique.get(doc_id).map(Vec::as_slice)
    }

    pub fn passage(&self, doc_id: DocId) -> Option<&CompressedPassage> {
        self.passages.get(doc_id)
    }

    pub fn exact_passages(&self) -> Option<&[MultiVector]> {
        self.exact.as_deref()
    }

    fn query<'a>(&self, query: &'a [Vec<f32>], weights: Option<&'a [f64]>) -> Check<Query<'a>> {
        let q = Query::new(query, weights, self.l2_normalize)?;
        if q.dim() != self.codec.centroids.dim() {
            return Err("query dimension mismatch");
        }
        Ok(q)
    }

    /// Verify a particular document, including a document pruned from search.
    pub fn certificate(
        &self,
        query: &[Vec<f32>],
        weights: Option<&[f64]>,
        doc_id: DocId,
    ) -> Check<MaxSimCertificate> {
        let q = self.query(query, weights)?;
        let exact = self
            .exact_passages()
            .ok_or("verification requires exact passages")?;
        let original = exact.get(doc_id).ok_or("invalid document ID")?;
        q.certificate(original, &self.codec.decode(&self.passages[doc_id])?)
    }

    /// Compute Q C^T once. Only the final rerank reads the residual payload.
    pub fn search(
        &self,
        query: &[Vec<f32>],
        weights: Option<&[f64]>,
        params: PlaidParams,
        k: usize,
    ) -> Check<SearchResult> {
        let q = self.query(query, weights)?;
        if !params.t_cs.is_finite() {
            return Err("expected a finite centroid threshold");
        }
        let centers = self.codec.centroids.rows();
        let mut active = vec![false; centers.len()];
        let mut candidates = std::collections::BTreeSet::new();
        let mut matrix = Vec::with_capacity(q.tokens.len());
        for token in q.tokens.iter() {
            let mut row = Vec::with_capacity(centers.len());
            let mut probes = Vec::with_capacity(centers.len());
            for (id, center) in centers.iter().enumerate() {
                let score = dot(token, center);
                row.push(score);
                active[id] |= score >= params.t_cs;
                probes.push(Hit { doc_id: id, score });
            }
            retain_top(&mut probes, params.n_probe);
            for probe in probes {
                candidates.extend(self.postings[probe.doc_id].iter().copied());
            }
            matrix.push(row);
        }
        let mut stats = PruningStats {
            total_docs: self.doc_count(),
            gathered_docs: candidates.len(),
            ..PruningStats::default()
        };

        // Threshold entire centroid columns. Keep negative interactions with
        // surviving columns, and omit passages that lose every column.
        let mut hits = Vec::with_capacity(candidates.len());
        let mut filtered = Vec::new();
        for doc_id in candidates {
            filtered.clear();
            filtered.extend(self.unique[doc_id].iter().copied().filter(|&id| active[id]));
            if !filtered.is_empty() {
                let score = centroid_score(&q, &matrix, &filtered)?;
                hits.push(Hit { doc_id, score });
            }
        }
        retain_top(&mut hits, params.n_cand1);
        stats.stage1_candidates = hits.len();

        // Restore all passage centroids for the second cut.
        for hit in &mut hits {
            hit.score = centroid_score(&q, &matrix, &self.unique[hit.doc_id])?;
        }
        retain_top(&mut hits, params.n_cand2);
        stats.stage2_candidates = hits.len();
        if k == 0 {
            hits.clear();
        }
        for hit in &mut hits {
            let decoded = self.codec.decode(&self.passages[hit.doc_id])?;
            hit.score = q.score(&decoded, |_, _, _| {})?;
            stats.decompressed_docs += 1;
        }
        retain_top(&mut hits, k);
        stats.pruning_ratio = 1. - stats.decompressed_docs as f64 / stats.total_docs as f64;
        Ok(SearchResult { hits, stats })
    }
}

fn centroid_score(q: &Query<'_>, matrix: &[Vec<f64>], ids: &[usize]) -> Check<f64> {
    let mut total = 0.;
    for (i, row) in matrix.iter().enumerate() {
        let best = ids
            .iter()
            .map(|&id| row[id])
            .fold(f64::NEG_INFINITY, f64::max);
        total += q.weight(i) * best;
    }
    checked_score(total)
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaidWorkload {
    pub documents: Vec<MultiVector>,
    pub queries: Vec<MultiVector>,
}

impl PlaidWorkload {
    /// Eight topics each have three related term directions. A passage pairs
    /// two of them with two terms from other topics. Queries independently
    /// sample a pair and one cross-topic term, with stronger contextual noise.
    pub fn generate(seed: u64) -> Self {
        const TOPICS: usize = 8;
        const TERMS: usize = 3;
        let mut rng = Rng(seed);
        let mut terms = Vec::new();
        for _ in 0..TOPICS {
            let topic: Vec<_> = (0..16).map(|_| rng.unit() as f32 - 0.5).collect();
            for _ in 0..TERMS {
                let mut term: Vec<_> = topic.iter().map(|x| x + rng.unit() as f32 - 0.5).collect();
                normalize(&mut term);
                terms.push(term);
            }
        }

        let mut sample = |topic: usize, extra: usize, noise: f32| {
            let first = rng.index(TERMS);
            let second = (first + 1 + rng.index(TERMS - 1)) % TERMS;
            let start = topic * TERMS;
            let mut ids = vec![start + first, start + second];
            for _ in 0..extra {
                // Sample cyclically, excluding the primary topic.
                ids.push((start + TERMS + rng.index(terms.len() - TERMS)) % terms.len());
            }
            ids.into_iter()
                .map(|id| {
                    let mut row = terms[id].clone();
                    for x in &mut row {
                        *x += noise * (2. * rng.unit() as f32 - 1.);
                    }
                    normalize(&mut row);
                    row
                })
                .collect()
        };
        Self {
            documents: (0..112).map(|i| sample(i % TOPICS, 2, 0.03)).collect(),
            queries: (0..500).map(|i| sample(i % TOPICS, 1, 0.08)).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ParityReport {
    pub queries: usize,
    pub k: usize,
    pub recall_at_k: f64,
    pub mrr_at_k: f64,
    pub ndcg_at_k: f64,
    pub top1_agreement: f64,
    pub mean_score_error: f64,
    pub max_score_error: f64,
    pub mean_stage1_pruning_ratio: f64,
    pub mean_stage2_pruning_ratio: f64,
    pub passed: bool,
}

/// Compare against uncompressed brute force. Recall and NDCG use the exact
/// top k as binary relevance judgments. MRR measures the reciprocal rank of
/// the exact winner. Score errors are absolute differences for the *same*
/// document across all returned hits. Both pruning ratios use the original
/// corpus size. The parity gate is inclusive on mean recall.
pub fn verify_plaid_recall_parity(
    index: &PlaidIndex,
    queries: &[MultiVector],
    params: PlaidParams,
    k: usize,
    min_recall: f64,
) -> Check<ParityReport> {
    let docs = index
        .exact_passages()
        .ok_or("verification requires exact passages")?;
    if queries.is_empty() || k == 0 || !(0.0..=1.0).contains(&min_recall) {
        return Err("invalid parity workload or recall gate");
    }
    let mut report = ParityReport {
        queries: queries.len(),
        k,
        ..ParityReport::default()
    };
    let mut scored = 0;
    for query in queries {
        let q = index.query(query, None)?;
        let exact = brute_force_top_k(&q.tokens, docs, None, false, k)?;
        let result = index.search(query, None, params, k)?;
        let ids: Vec<_> = result.hits.iter().map(|h| h.doc_id as u64).collect();
        let relevant: Judgments = exact.iter().map(|h| (h.doc_id as u64, 1)).collect();
        let best = exact[0].doc_id as u64;
        report.recall_at_k += recall_at_k(&ids, &relevant, k);
        report.ndcg_at_k += ndcg_at_k(&ids, &relevant, k);
        report.mrr_at_k += mrr_at_k(&[(&ids, &Judgments::from([(best, 1)]))], k);
        report.top1_agreement += f64::from(ids.first() == Some(&best));
        for hit in result.hits {
            let original = q.score(&docs[hit.doc_id], |_, _, _| {})?;
            let error = (original - hit.score).abs();
            report.mean_score_error += error;
            report.max_score_error = report.max_score_error.max(error);
            scored += 1;
        }
        let stats = result.stats;
        report.mean_stage1_pruning_ratio += 1. - stats.stage1_candidates as f64 / docs.len() as f64;
        report.mean_stage2_pruning_ratio += stats.pruning_ratio;
    }
    let count = queries.len() as f64;
    report.recall_at_k /= count;
    report.mrr_at_k /= count;
    report.ndcg_at_k /= count;
    report.top1_agreement /= count;
    report.mean_score_error /= scored.max(1) as f64;
    report.mean_stage1_pruning_ratio /= count;
    report.mean_stage2_pruning_ratio /= count;
    report.passed = report.recall_at_k >= min_recall;
    Ok(report)
}

/// Reproducible 500-query benchmark with a 95% recall@10 gate.
pub fn benchmark_plaid(seed: u64) -> Check<ParityReport> {
    let workload = PlaidWorkload::generate(seed);
    let config = PlaidConfig {
        kmeans: KMeansConfig {
            centroids: 40,
            seed,
            max_iterations: 12,
            tolerance: 1e-6,
        },
        bits: ResidualBits::Four,
        calibration: Calibration::Uniform,
        l2_normalize: false, // The generator already produces unit vectors.
        keep_exact: true,
    };
    let index = PlaidIndex::build(&workload.documents, config)?;
    let params = PlaidParams {
        n_probe: 3,
        t_cs: 0.25,
        n_cand1: 36,
        n_cand2: 20,
    };
    verify_plaid_recall_parity(&index, &workload.queries, params, 10, 0.95)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!(
            (a - b).abs() <= 1e-10 * 1_f64.max(a.abs()).max(b.abs()),
            "{a} != {b}"
        );
    }

    #[test]
    fn plaid_recall_parity_500_queries() -> Check<()> {
        let report = benchmark_plaid(42)?;
        println!("{report:#?}");
        assert_eq!((report.queries, report.k), (500, 10));
        assert!(report.passed && report.recall_at_k >= 0.95);
        assert!(report.mean_stage1_pruning_ratio >= 0.5);
        assert!(report.mean_stage2_pruning_ratio >= 0.75);
        assert!(report.mean_stage1_pruning_ratio < report.mean_stage2_pruning_ratio);
        assert!(report.mean_score_error > 0. && report.max_score_error >= report.mean_score_error);
        Ok(())
    }
    fn kmeans(centroids: usize) -> KMeansConfig {
        KMeansConfig {
            centroids,
            seed: 42,
            max_iterations: 32,
            tolerance: 0.,
        }
    }

    #[test]
    fn centroid_distances_break_ties_by_id_and_use_f64() -> Check<()> {
        let c = Centroids::new(vec![vec![-1., 1.], vec![1., 1.]])?;
        assert_eq!(c.dim(), 2);
        assert_eq!(c.nearest(&[0., -1.]), (0, 5.));
        let huge = Centroids::new(vec![vec![-f32::MAX]])?;
        assert_eq!(
            huge.nearest(&[f32::MAX]).1,
            (2. * f64::from(f32::MAX)).powi(2)
        );
        Ok(())
    }

    #[test]
    fn centroid_inputs_require_finite_rectangular_samples() {
        for rows in [
            vec![],
            vec![vec![]],
            vec![vec![1.], vec![2., 3.]],
            vec![vec![f32::NAN]],
            vec![vec![f32::INFINITY]],
        ] {
            assert!(Centroids::train(&rows, kmeans(1)).is_err());
            assert!(Centroids::new(rows).is_err());
        }
    }

    #[test]
    fn kmeans_rejects_bad_budgets_and_tolerances() {
        let rows = [vec![1.]];
        let fit = |config| Centroids::train(&rows, config);
        for k in [0, 2, usize::MAX] {
            assert!(fit(kmeans(k)).is_err());
        }
        assert!(fit(KMeansConfig {
            max_iterations: 0,
            ..kmeans(1)
        })
        .is_err());
        for tolerance in [-1., f64::NAN, f64::INFINITY] {
            assert!(fit(KMeansConfig {
                tolerance,
                ..kmeans(1)
            })
            .is_err());
        }
    }

    #[test]
    fn kmeans_seed_reproduces_codebook_and_diagnostics() -> Check<()> {
        let rows: MultiVector = (0..20)
            .map(|i| vec![i as f32, (i * i % 7) as f32])
            .collect();
        let fit = |seed| Centroids::train(&rows, KMeansConfig { seed, ..kmeans(4) });
        let first = fit(0)?;
        assert_eq!(first, fit(0)?);
        assert_ne!(first.0, fit(1)?.0);
        Ok(())
    }

    #[test]
    fn kmeans_recovers_separated_means() -> Check<()> {
        let rows = [vec![-10., 2.], vec![-8., 4.], vec![8., 0.], vec![10., 2.]];
        let (book, stats) = Centroids::train(&rows, kmeans(2))?;
        assert!(book.rows().contains(&vec![-9., 3.]));
        assert!(book.rows().contains(&vec![9., 1.]));
        assert!(stats.converged);
        assert_eq!(stats.empty_reseeds, 0);
        assert_eq!(stats.inertia_history, [16., 8., 8.]);
        Ok(())
    }

    #[test]
    fn kmeans_inertia_is_monotone_and_includes_final_assignments() -> Check<()> {
        let mut rng = Rng(23);
        let rows: MultiVector = (0..60)
            .map(|_| (0..5).map(|_| rng.unit() as f32).collect())
            .collect();
        for k in [1, 3, 10, 23] {
            let (book, stats) = Centroids::train(&rows, kmeans(k))?;
            let history = stats.inertia_history;
            assert!(history.windows(2).all(|w| w[0] >= w[1]));
            let final_error = rows.iter().map(|v| book.nearest(v).1).sum::<f64>();
            assert!(history[0] > final_error);
            close(*history.last().unwrap(), final_error);
        }
        Ok(())
    }

    #[test]
    fn kmeans_iteration_limit_and_tolerance_have_distinct_outcomes() -> Check<()> {
        let rows = [vec![-2.], vec![2.]];
        let (one, limited) = Centroids::train(
            &rows,
            KMeansConfig {
                max_iterations: 1,
                ..kmeans(1)
            },
        )?;
        let (two, stopped) = Centroids::train(
            &rows,
            KMeansConfig {
                tolerance: 2.,
                ..kmeans(1)
            },
        )?;
        assert_eq!(one, two);
        assert_eq!(one.rows(), [vec![0.]]);
        assert_eq!(limited.inertia_history, [16., 8.]);
        assert_eq!(limited.inertia_history, stopped.inertia_history);
        assert!(!limited.converged && stopped.converged);
        Ok(())
    }

    #[test]
    fn kmeans_duplicate_tokens_preserve_redundant_centers() -> Check<()> {
        let rows = vec![vec![1., -2.]; 4];
        let (book, stats) = Centroids::train(&rows, kmeans(4))?;
        assert_eq!(book.rows(), rows);
        assert_eq!(stats.empty_reseeds, 3);
        assert_eq!(stats.inertia_history, [0., 0.]);
        assert!(stats.converged);
        Ok(())
    }

    #[test]
    fn kmeans_reseeds_empty_cluster_with_largest_remaining_error() -> Check<()> {
        // The first update moves centroid 0 to (5, 0.5), losing both members.
        let rows = [
            vec![2., 0.],
            vec![3., 0.],
            vec![9., 0.],
            vec![0., 1.],
            vec![7., 1.],
            vec![1., 2.],
            vec![7., 2.],
            vec![8., 2.],
            vec![8., 3.],
            vec![5., 5.],
            vec![6., 5.],
        ];
        let config = KMeansConfig {
            seed: 7855,
            max_iterations: 2,
            ..kmeans(4)
        };
        let (book, stats) = Centroids::train(&rows, config)?;
        assert_eq!(stats.empty_reseeds, 1);
        assert_eq!(book.rows()[0], [9., 0.]);
        assert!(stats.inertia_history[2] < stats.inertia_history[1]);
        Ok(())
    }

    #[test]
    fn kmeans_plus_plus_covers_distinct_samples_without_repeats() -> Check<()> {
        let rows = [vec![1.], vec![1.], vec![2.], vec![100.], vec![101.]];
        let (book, stats) = Centroids::train(&rows, kmeans(4))?;
        assert!(rows.iter().all(|row| book.rows().contains(row)));
        assert_eq!(stats.inertia_history, [0., 0.]);
        assert_eq!(stats.empty_reseeds, 0);
        Ok(())
    }

    #[test]
    fn one_token_maxsim_is_the_inner_product() -> Check<()> {
        let r = maxsim(&[vec![1., -2., 3.]], &[vec![0.5, 2., 4.]], None, false)?;
        assert_eq!(r.score, 8.5);
        assert_eq!(r.alignments, [(0, 0, 8.5)]);
        Ok(())
    }

    #[test]
    fn independent_maxima_can_reuse_a_passage_token() -> Check<()> {
        let q = [vec![1., 0.], vec![0., 1.], vec![1., 1.]];
        let d = [vec![-3., 5.], vec![4., 3.], vec![1., 1.]];
        let r = maxsim(&q, &d, None, false)?;
        assert_eq!(r.alignments, [(0, 1, 4.), (1, 0, 5.), (2, 1, 7.)]);
        assert_eq!(r.score, 16.);
        Ok(())
    }

    #[test]
    fn negative_similarities_are_not_clipped() -> Check<()> {
        let r = maxsim(&[vec![1.]], &[vec![-8.], vec![-2.]], None, false)?;
        assert_eq!(r.score, -2.);
        assert_eq!(r.alignments, [(0, 1, -2.)]);
        Ok(())
    }

    #[test]
    fn signed_and_zero_weights_apply_after_maximization() -> Check<()> {
        let q = [vec![1.], vec![-1.], vec![2.]];
        let d = [vec![-2.], vec![4.]];
        let r = maxsim(&q, &d, Some(&[-2., 0.5, 0.]), false)?;
        assert_eq!(r.score, -7.);
        assert_eq!(r.alignments, [(0, 1, 4.), (1, 0, 2.), (2, 1, 8.)]);
        Ok(())
    }

    #[test]
    fn duplicating_query_tokens_scales_score_but_document_duplicates_do_not() -> Check<()> {
        let q = vec![vec![2., 3.]; 4];
        let d = vec![vec![1., 2.]; 3];
        let r = maxsim(&q, &d, None, false)?;
        assert_eq!(r.score, 4. * maxsim(&q[..1], &d[..1], None, false)?.score);
        assert!(r.alignments.iter().all(|&(_, j, _)| j == 0));
        Ok(())
    }

    #[test]
    fn normalization_changes_winner_and_preserves_input() -> Check<()> {
        let q = [vec![2., 0.]];
        let d = [vec![4., 3.], vec![1., 0.]];
        assert_eq!(maxsim(&q, &d, None, false)?.alignments, [(0, 0, 8.)]);
        assert_eq!(maxsim(&q, &d, None, true)?.alignments, [(0, 1, 1.)]);
        assert_eq!(d[0], [4., 3.]);
        Ok(())
    }

    #[test]
    fn zero_vectors_stay_zero_and_ties_favor_first_token() -> Check<()> {
        let q = [vec![0.], vec![1.]];
        let d = [vec![-2.], vec![0.], vec![0.]];
        let r = maxsim(&q, &d, None, true)?;
        assert_eq!(r.alignments, [(0, 0, 0.), (1, 1, 0.)]);
        assert_eq!(r.score, 0.);
        Ok(())
    }

    #[test]
    fn normalization_handles_extreme_finite_magnitudes() -> Check<()> {
        let q = [vec![f32::MAX], vec![-f32::from_bits(1)]];
        assert_eq!(maxsim(&q, &q, None, true)?.score, 2.);
        assert!(maxsim(&q, &q, None, false)?.score.is_finite());
        Ok(())
    }

    #[test]
    fn maxsim_rejects_missing_ragged_or_mismatched_tokens() {
        let valid = [vec![1., 1.]];
        for bad in [
            vec![],
            vec![vec![]],
            vec![vec![0.]],
            vec![vec![1., 2.], vec![0.]],
        ] {
            assert!(maxsim(&valid, &bad, None, false).is_err());
            assert!(maxsim(&bad, &valid, None, true).is_err());
        }
    }

    #[test]
    fn maxsim_validates_nonwinning_tokens_and_zero_weight_rows() {
        let good = [vec![1.]];
        for x in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let bad = [vec![2.], vec![x]];
            assert!(maxsim(&good, &bad, None, false).is_err());
            assert!(maxsim(&bad, &good, Some(&[1., 0.]), true).is_err());
        }
    }

    #[test]
    fn invalid_weights_and_score_overflow_fail() {
        let rows = [vec![2.]];
        for weights in [
            vec![],
            vec![1., 2.],
            vec![f64::NAN],
            vec![f64::INFINITY],
            vec![f64::MAX],
        ] {
            assert!(maxsim(&rows, &rows, Some(&weights), false).is_err());
        }
        let q = [vec![1.], vec![1.]];
        assert!(maxsim(&q, &q, Some(&[f64::MAX; 2]), false).is_err());
    }

    #[test]
    fn brute_force_orders_equal_scores_by_corpus_offset_at_cutoff() -> Check<()> {
        let docs = [4., 4., 5., 4., 1.].map(|x| vec![vec![x]]);
        let hits = brute_force_top_k(&[vec![1.]], &docs, None, false, 3)?;
        assert_eq!(
            hits,
            [
                Hit {
                    doc_id: 2,
                    score: 5.
                },
                Hit {
                    doc_id: 0,
                    score: 4.
                },
                Hit {
                    doc_id: 1,
                    score: 4.
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn brute_force_handles_zero_and_oversized_k_and_empty_corpus() -> Check<()> {
        let docs = [vec![vec![2.]], vec![vec![-3.]]];
        let q = [vec![1.]];
        assert!(brute_force_top_k(&q, &docs, None, false, 0)?.is_empty());
        assert!(brute_force_top_k(&q, &[], None, false, 10)?.is_empty());
        let hits = brute_force_top_k(&q, &docs, Some(&[-1.]), true, usize::MAX)?;
        assert_eq!(
            hits,
            [
                Hit {
                    doc_id: 1,
                    score: 1.
                },
                Hit {
                    doc_id: 0,
                    score: -1.
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn brute_force_validates_entire_corpus_even_at_zero_k() {
        let docs = [vec![vec![2.]], vec![vec![3., 4.]]];
        for k in [0, 1, 2] {
            assert!(brute_force_top_k(&[vec![1.]], &docs, None, false, k).is_err());
        }
    }

    #[test]
    fn two_bit_codes_have_little_endian_layout_and_zero_padding() {
        let mut bytes = vec![];
        ResidualBits::Two.pack(&[0, 1, 2, 3, 3, 1, 2], &mut bytes);
        assert_eq!(bytes, [0b11100100, 0b00100111]);
    }

    #[test]
    fn four_bit_codes_have_low_nibble_first_and_odd_tail() {
        let mut bytes = vec![];
        ResidualBits::Four.pack(&[0, 15, 3, 9, 10], &mut bytes);
        assert_eq!(bytes, [0xf0, 0x93, 0x0a]);
    }

    #[test]
    fn all_byte_patterns_round_trip_in_both_modes() {
        for bits in [ResidualBits::Two, ResidualBits::Four] {
            for byte in 0..=u8::MAX {
                let codes: Vec<_> = (0..8 / bits.width())
                    .map(|i| bits.code(&[byte], i) as u8)
                    .collect();
                let mut packed = vec![];
                bits.pack(&codes, &mut packed);
                assert_eq!(packed, [byte]);
            }
        }
    }

    fn zero_codec(
        samples: &[Vec<f32>],
        bits: ResidualBits,
        mode: Calibration,
    ) -> Check<ResidualCodec> {
        let book = Centroids::new(vec![vec![0.; samples[0].len()]])?;
        ResidualCodec::fit(book, samples, bits, mode)
    }

    #[test]
    fn packed_tokens_restart_on_byte_boundaries_at_every_dimension() -> Check<()> {
        for bits in [ResidualBits::Two, ResidualBits::Four] {
            let levels = (1 << bits.width()) as f32;
            for d in 1..=35 {
                let rows = [vec![0.; d], vec![levels; d], vec![1.5; d]];
                let codec = zero_codec(&rows, bits, Calibration::Uniform)?;
                let p = codec.encode(&rows)?;
                assert_eq!(p.packed_residuals().len(), 3 * d.div_ceil(8 / bits.width()));
                let expected = vec![vec![0.5; d], vec![levels - 0.5; d], vec![1.5; d]];
                assert_eq!(codec.decode(&p)?, expected);
                assert_eq!(codec.encode(&expected)?, p);
            }
        }
        Ok(())
    }

    #[test]
    fn compression_stats_include_actual_packed_bytes_and_ids() -> Check<()> {
        for (dim, bits, bytes) in [
            (128, ResidualBits::Two, 36),
            (128, ResidualBits::Four, 68),
            (13, ResidualBits::Two, 8),
            (13, ResidualBits::Four, 11),
        ] {
            let rows = vec![vec![1.; dim]; 3];
            let encoded = zero_codec(&rows, bits, Calibration::Uniform)?.encode(&rows)?;
            let stats = encoded.stats();
            assert_eq!(stats.original_bytes, 12 * dim);
            assert_eq!(stats.payload_bytes, 3 * bytes);
            assert_eq!(stats.bytes_per_vector, bytes as f64);
            close(stats.compression_ratio, 4. * dim as f64 / bytes as f64);
        }
        Ok(())
    }

    #[test]
    fn uniform_calibration_is_per_dimension_and_relative_to_nearest_center() -> Check<()> {
        let c = Centroids::new(vec![vec![10., 2.], vec![-10., 2.]])?;
        let rows = [vec![-12., 2.], vec![12., 10.]];
        let codec = ResidualCodec::fit(c, &rows, ResidualBits::Two, Calibration::Uniform)?;
        assert_eq!(
            codec.bucket_edges(),
            [vec![-2., -1., 0., 1., 2.], vec![0., 2., 4., 6., 8.]]
        );
        let encoded = codec.encode(&rows)?;
        assert_eq!(encoded.centroid_ids(), [1, 0]);
        assert_eq!(encoded.packed_residuals(), [0, 15]);
        assert_eq!(codec.decode(&encoded)?, [vec![-11.5, 3.], vec![11.5, 9.]]);
        Ok(())
    }

    #[test]
    fn empirical_quantiles_track_outliers_and_interpolate() -> Check<()> {
        let rows = [100., 1., 0., 3.].map(|x| vec![x]);
        let codec = zero_codec(&rows, ResidualBits::Two, Calibration::Quantile)?;
        assert_eq!(codec.bucket_edges()[0], [0., 0.75, 2., 27.25, 100.]);
        let encoded = codec.encode(&rows)?;
        assert_eq!(encoded.packed_residuals(), [3, 1, 0, 2]);
        Ok(())
    }

    #[test]
    fn repeated_quantile_and_constant_coordinates_reconstruct_exactly() -> Check<()> {
        let rows = [0., 2., 2., 2., 8.].map(|x| vec![x, -5.]);
        for bits in [ResidualBits::Two, ResidualBits::Four] {
            let codec = zero_codec(&rows, bits, Calibration::Quantile)?;
            let decoded = codec.decode(&codec.encode(&rows)?)?;
            assert_eq!(decoded[1], rows[1]);
            assert!(decoded.iter().all(|r| r[1] == -5.));
        }
        Ok(())
    }

    #[test]
    fn codec_rejects_bad_shapes_nonfinite_and_out_of_sample_residuals() -> Check<()> {
        let rows = [vec![-1.], vec![1.]];
        let codec = zero_codec(&rows, ResidualBits::Two, Calibration::Uniform)?;
        for bad in [
            vec![],
            vec![vec![]],
            vec![vec![0., 1.]],
            vec![vec![f32::NAN]],
        ] {
            assert!(codec.encode(&bad).is_err());
            assert!(ResidualCodec::fit(
                codec.centroids().clone(),
                &bad,
                codec.bits(),
                Calibration::Quantile
            )
            .is_err());
        }
        assert!(codec.encode(&[vec![1.1]]).is_err());
        assert!(codec.encode(&[vec![-2.]]).is_err());
        Ok(())
    }

    #[test]
    fn decode_rejects_incompatible_layout_or_unknown_centroid() -> Check<()> {
        let rows = [vec![1.], vec![2.]];
        let other = zero_codec(&rows, ResidualBits::Four, Calibration::Uniform)?;
        let wrong_dim = zero_codec(&[vec![0., 0.]], ResidualBits::Two, Calibration::Uniform)?;
        let book = Centroids::new(rows.to_vec())?;
        let encoded = ResidualCodec::fit(book, &rows, ResidualBits::Two, Calibration::Uniform)?
            .encode(&rows)?;
        assert!(other.decode(&encoded).is_err());
        assert!(wrong_dim.decode(&encoded).is_err());
        assert!(zero_codec(&rows, ResidualBits::Two, Calibration::Uniform)?
            .decode(&encoded)
            .is_err());
        Ok(())
    }

    #[test]
    fn four_bits_strictly_reduce_total_error_on_dense_residuals() -> Check<()> {
        let rows: Vec<_> = (0..257).map(|i| vec![i as f32, (i % 7) as f32]).collect();
        let error = |bits| -> Check<f64> {
            let c = zero_codec(&rows, bits, Calibration::Uniform)?;
            Ok(c.reconstruction_errors(&rows, &c.encode(&rows)?)?
                .iter()
                .map(|e| e.l2.powi(2))
                .sum())
        };
        let two = error(ResidualBits::Two)?;
        let four = error(ResidualBits::Four)?;
        assert!(four > 0. && four < two / 10.);
        Ok(())
    }

    #[test]
    fn exact_reconstruction_errors_match_rectangular_bucket_geometry() -> Check<()> {
        let rows = [vec![-12., -16.], vec![12., 16.], vec![-9., -12.]];
        let c = zero_codec(&rows, ResidualBits::Two, Calibration::Uniform)?;
        let errors = c.reconstruction_errors(&rows, &c.encode(&rows)?)?;
        for e in &errors[..2] {
            assert_eq!((e.linf, e.l2), (4., 5.));
            assert_eq!((e.linf_half_width, e.l2_half_width), (4., 5.));
            close(e.linf_bound, 4.);
            close(e.l2_bound, 5.);
        }
        assert_eq!((errors[2].linf, errors[2].l2), (0., 0.));
        Ok(())
    }

    #[test]
    fn midpoint_rounding_is_included_in_the_reconstruction_bound() -> Check<()> {
        let eps = f32::EPSILON;
        let rows = [vec![1.], vec![1. + eps], vec![1. + 4. * eps]];
        let c = zero_codec(&rows, ResidualBits::Two, Calibration::Uniform)?;
        let errors = c.reconstruction_errors(&rows, &c.encode(&rows)?)?;
        let e = errors[1];
        assert_eq!(e.linf, f64::from(eps));
        assert_eq!(e.linf_half_width, f64::from(eps) / 2.);
        assert!(e.linf <= e.linf_bound && e.l2 <= e.l2_bound);
        Ok(())
    }

    #[test]
    fn errors_require_matching_token_shapes_and_buckets() -> Check<()> {
        let rows = [vec![0.], vec![1.]];
        let c = zero_codec(&rows, ResidualBits::Two, Calibration::Uniform)?;
        let p = c.encode(&rows)?;
        assert!(c.reconstruction_errors(&rows[..1], &p).is_err());
        assert!(c.reconstruction_errors(&[vec![1.], vec![0.]], &p).is_err());
        assert!(c
            .reconstruction_errors(&[vec![1., 0.], vec![0., 1.]], &p)
            .is_err());
        Ok(())
    }

    #[test]
    fn reconstruction_and_score_certificates_hold_for_both_calibrations_and_widths() -> Check<()> {
        let mut rng = Rng(64);
        let rows: MultiVector = (0..96)
            .map(|_| (0..13).map(|_| rng.unit() as f32 - 0.5).collect())
            .collect();
        let (book, _) = Centroids::train(&rows, kmeans(8))?;
        for bits in [ResidualBits::Two, ResidualBits::Four] {
            for mode in [Calibration::Uniform, Calibration::Quantile] {
                let c = ResidualCodec::fit(book.clone(), &rows, bits, mode)?;
                for doc in rows.chunks(6) {
                    let p = c.encode(doc)?;
                    let decoded = c.decode(&p)?;
                    for ((x, y), e) in doc
                        .iter()
                        .zip(&decoded)
                        .zip(c.reconstruction_errors(doc, &p)?)
                    {
                        let linf = x
                            .iter()
                            .zip(y)
                            .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs())
                            .fold(0., f64::max);
                        assert_eq!(linf, e.linf);
                        assert_eq!(squared_distance(x, y).sqrt(), e.l2);
                        assert!(e.linf <= e.linf_bound && e.l2 <= e.l2_bound);
                    }
                    for q in rows.chunks(3) {
                        let cert = maxsim_error_certificate(
                            q,
                            doc,
                            &decoded,
                            Some(&[1., -0.25, 2.]),
                            false,
                        )?;
                        assert!(cert.verified(), "{cert:?}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn weighted_certificate_can_attain_equality() -> Check<()> {
        let q = [vec![3., 4.], vec![6., 8.]];
        let d = [vec![3., 4.]];
        let cert = maxsim_error_certificate(&q, &d, &[vec![0., 0.]], Some(&[-2., -0.5]), false)?;
        assert!(cert.verified());
        assert_eq!(cert.exact_score, -75.);
        assert_eq!(cert.reconstructed_score, 0.);
        assert_eq!(cert.absolute_error, 75.);
        assert_eq!(cert.max_token_l2, 5.);
        assert_eq!((cert.bound, cert.aligned_bound), (75., 75.));
        Ok(())
    }

    #[test]
    fn alignment_bound_uses_both_winners_when_reconstruction_flips_argmax() -> Check<()> {
        let a = [vec![3.], vec![1.]];
        let b = [vec![3.], vec![5.]];
        for (original, decoded) in [(&a, &b), (&b, &a)] {
            let cert = maxsim_error_certificate(&[vec![1.]], original, decoded, None, false)?;
            assert_eq!(cert.absolute_error, 2.);
            assert_eq!(cert.aligned_bound, 4.);
            assert!(cert.verified());
        }
        Ok(())
    }

    #[test]
    fn aligned_bound_ignores_large_errors_on_irrelevant_tokens() -> Check<()> {
        let a = [vec![2.], vec![-100.]];
        let b = [vec![1.], vec![-1.]];
        let cert = maxsim_error_certificate(&[vec![2.]], &a, &b, None, false)?;
        assert!(cert.verified());
        assert_eq!(cert.bound, 198.);
        assert_eq!(cert.aligned_bound, 2.);
        assert_eq!(cert.absolute_error, 2.);
        Ok(())
    }

    #[test]
    fn certificate_zero_vectors_and_large_weights_are_finite() -> Check<()> {
        let d = [vec![0.]];
        let c = maxsim_error_certificate(&[vec![2.]], &d, &d, Some(&[f64::MAX]), false)?;
        assert_eq!(c.bound, 0.);
        assert!(c.verified());
        let c = maxsim_error_certificate(&d, &d, &[vec![1.]], None, true)?;
        assert_eq!(c.aligned_bound, 0.);
        assert!(c.verified());
        Ok(())
    }

    #[test]
    fn certificate_bounds_normalized_documents_in_the_scored_space() -> Check<()> {
        let q = [vec![2., 0.]];
        let a = [vec![3., 0.]];
        let b = [vec![10., 0.]];
        let c = maxsim_error_certificate(&q, &a, &b, None, true)?;
        assert_eq!(c.max_token_l2, 0.);
        assert_eq!((c.exact_score, c.reconstructed_score), (1., 1.));
        assert!(c.verified());
        Ok(())
    }

    #[test]
    fn certificate_accounts_for_f64_score_and_norm_rounding() -> Check<()> {
        for (q, a, b, w) in [
            (vec![1.; 3], vec![1.; 3], vec![0.; 3], 1.),
            (vec![1.], vec![3.], vec![2.], 0.1),
            (
                vec![1.; 2],
                vec![2_f32.powi(53), 2.],
                vec![2_f32.powi(53), 1.],
                1.,
            ),
        ] {
            let c = maxsim_error_certificate(&[q], &[a], &[b], Some(&[w]), false)?;
            assert!(c.absolute_error > c.bound);
            assert!(c.verified());
            assert!(!MaxSimCertificate {
                absolute_error: c.bound + c.roundoff + 1.,
                ..c
            }
            .verified());
        }
        Ok(())
    }

    #[test]
    fn certificate_handles_subnormal_weight_rounding() -> Check<()> {
        let weight = f64::from_bits(1);
        let c = maxsim_error_certificate(
            &[vec![1.]],
            &[vec![0.5]],
            &[vec![0.625]],
            Some(&[weight]),
            false,
        )?;
        assert_eq!(c.absolute_error, weight);
        assert_eq!(c.bound, 0.);
        assert!(c.verified());
        Ok(())
    }

    #[test]
    fn certificate_rejects_mismatched_counts_dimensions_and_nonfinite_tokens() {
        let q = [vec![0.]];
        for bad in [vec![vec![0.]; 2], vec![vec![1., 1.]], vec![vec![f32::NAN]]] {
            assert!(maxsim_error_certificate(&q, &q, &bad, None, false).is_err());
        }
    }

    fn config(k: usize) -> PlaidConfig {
        PlaidConfig {
            kmeans: kmeans(k),
            bits: ResidualBits::Two,
            calibration: Calibration::Uniform,
            l2_normalize: false,
            keep_exact: true,
        }
    }

    fn axes_index() -> Check<PlaidIndex> {
        let axes = vec![vec![1., 0.], vec![0., 1.], vec![-1., 0.], vec![0., -1.]];
        let codec = ResidualCodec::fit(
            Centroids::new(axes.clone())?,
            &axes,
            ResidualBits::Two,
            Calibration::Uniform,
        )?;
        let docs = [
            vec![1, 0, 1],
            vec![0],
            vec![1],
            vec![2],
            vec![3],
            vec![2, 3],
        ]
        .map(|ids| ids.into_iter().map(|i| axes[i].clone()).collect());
        PlaidIndex::new(codec, &docs, false, true)
    }

    #[test]
    fn index_deduplicates_postings_without_losing_token_order() -> Check<()> {
        let index = axes_index()?;
        assert_eq!(index.doc_count(), 6);
        assert_eq!(index.posting_list(0), Some([0, 1].as_slice()));
        assert_eq!(index.posting_list(1), Some([0, 2].as_slice()));
        assert_eq!(index.unique_centroids(0), Some([0, 1].as_slice()));
        assert_eq!(index.passage(0).unwrap().centroid_ids(), [1, 0, 1]);
        assert_eq!(index.codec().centroids().dim(), 2);
        assert!(index.posting_list(4).is_none());
        assert!(index.unique_centroids(6).is_none());
        assert!(index.passage(6).is_none());
        Ok(())
    }

    #[test]
    fn probe_breadth_monotonically_expands_the_union() -> Check<()> {
        let index = axes_index()?;
        for (n_probe, expected) in [0, 2, 3, 5, 6, 6].into_iter().enumerate() {
            let params = PlaidParams {
                n_probe,
                ..PlaidParams::default()
            };
            let r = index.search(&[vec![2., 1.]], None, params, 10)?;
            assert_eq!(r.stats.gathered_docs, expected);
            assert_eq!(r.stats.stage1_candidates, expected);
            assert_eq!(r.stats.stage2_candidates, expected);
            assert_eq!(r.hits.len(), expected);
        }
        Ok(())
    }

    #[test]
    fn probes_are_per_query_token_and_overlapping_lists_are_deduplicated() -> Check<()> {
        let q = [vec![2., 0.], vec![0., 1.], vec![2., 0.]];
        let params = PlaidParams {
            n_probe: 1,
            ..PlaidParams::default()
        };
        let r = axes_index()?.search(&q, None, params, 6)?;
        assert_eq!(r.stats.gathered_docs, 3);
        assert_eq!(
            r.hits,
            [
                Hit {
                    doc_id: 0,
                    score: 5.
                },
                Hit {
                    doc_id: 1,
                    score: 4.
                },
                Hit {
                    doc_id: 2,
                    score: 1.
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn tied_probes_and_scores_favor_lower_ids() -> Check<()> {
        let params = PlaidParams {
            n_probe: 1,
            ..PlaidParams::default()
        };
        let r = axes_index()?.search(&[vec![0., 0.]], None, params, 6)?;
        assert_eq!(
            r.hits,
            [
                Hit {
                    doc_id: 0,
                    score: 0.
                },
                Hit {
                    doc_id: 1,
                    score: 0.
                }
            ]
        );
        Ok(())
    }

    #[test]
    fn raising_threshold_monotonically_prunes_and_keeps_equalities() -> Check<()> {
        let index = axes_index()?;
        for (t_cs, n) in [(-3., 6), (-1., 5), (0., 3), (1., 3), (2., 2), (3., 0)] {
            let params = PlaidParams {
                t_cs,
                ..PlaidParams::default()
            };
            let r = index.search(&[vec![2., 1.]], None, params, 6)?;
            assert_eq!(r.stats.gathered_docs, 6);
            assert_eq!(r.stats.stage1_candidates, n);
            assert_eq!(r.stats.stage2_candidates, n);
            assert_eq!(r.stats.decompressed_docs, n);
            close(r.stats.pruning_ratio, 1. - n as f64 / 6.);
        }
        Ok(())
    }

    #[test]
    fn stage_two_restores_thresholded_centroids_before_cutting() -> Check<()> {
        // Stage one drops (0,0.75) so the two scores are -1 and 0.9.
        // Full centroid scoring reverses them to 1.75 and 0.9.
        let docs = [vec![vec![1., -2.], vec![0., 0.75]], vec![vec![0.9, 0.]]];
        let index = PlaidIndex::build(&docs, config(3))?;
        let q = [vec![1., 0.], vec![0., 1.]];
        let params = PlaidParams {
            t_cs: 0.8,
            n_cand1: 2,
            n_cand2: 1,
            ..PlaidParams::default()
        };
        let r = index.search(&q, None, params, 1)?;
        assert_eq!(r.stats.stage1_candidates, 2);
        assert_eq!(r.stats.stage2_candidates, 1);
        assert_eq!(
            r.hits,
            [Hit {
                doc_id: 0,
                score: 1.75
            }]
        );
        let early = index.search(
            &q,
            None,
            PlaidParams {
                n_cand1: 1,
                ..params
            },
            1,
        )?;
        assert_eq!(early.hits[0].doc_id, 1);
        Ok(())
    }

    #[test]
    fn both_caps_are_monotone_and_neither_stage_adds_candidates() -> Check<()> {
        let index = axes_index()?;
        for n_cand1 in 0..=7 {
            for n_cand2 in 0..=7 {
                let params = PlaidParams {
                    n_cand1,
                    n_cand2,
                    ..PlaidParams::default()
                };
                let r = index.search(&[vec![1., 0.]], None, params, 2)?;
                let stats = r.stats;
                assert_eq!(stats.total_docs, 6);
                assert_eq!(stats.stage1_candidates, 6.min(n_cand1));
                assert_eq!(
                    stats.stage2_candidates,
                    stats.stage1_candidates.min(n_cand2)
                );
                assert_eq!(stats.decompressed_docs, stats.stage2_candidates);
                assert_eq!(r.hits.len(), 2.min(stats.decompressed_docs));
            }
        }
        Ok(())
    }

    #[test]
    fn signed_weights_affect_both_candidate_cuts_and_final_scores() -> Check<()> {
        let index = axes_index()?;
        for (n_cand1, n_cand2) in [(1, 6), (6, 1), (1, 1)] {
            let params = PlaidParams {
                n_cand1,
                n_cand2,
                ..PlaidParams::default()
            };
            let r = index.search(&[vec![1., 0.]], Some(&[-2.]), params, 6)?;
            assert_eq!(
                r.hits,
                [Hit {
                    doc_id: 3,
                    score: 2.
                }]
            );
        }
        Ok(())
    }

    #[test]
    fn residual_rerank_breaks_centroid_ties_without_exact_storage() -> Check<()> {
        let docs = [0., 5., 4.].map(|x| vec![vec![x]]);
        let index = PlaidIndex::build(
            &docs,
            PlaidConfig {
                keep_exact: false,
                ..config(1)
            },
        )?;
        let q = [vec![1.]];
        let params = PlaidParams {
            n_cand2: 2,
            ..PlaidParams::default()
        };
        let r = index.search(&q, None, params, 1)?;
        assert_eq!(r.stats.decompressed_docs, 2);
        assert_eq!(
            r.hits,
            [Hit {
                doc_id: 1,
                score: 4.375
            }]
        );
        assert!(index.exact_passages().is_none());
        assert!(index.certificate(&q, None, 1).is_err());
        assert!(verify_plaid_recall_parity(&index, &[q.to_vec()], params, 1, 1.).is_err());
        Ok(())
    }

    #[test]
    fn full_budget_matches_decompressed_brute_force_for_both_bit_widths() -> Check<()> {
        let workload = PlaidWorkload::generate(7);
        for bits in [ResidualBits::Two, ResidualBits::Four] {
            let cfg = PlaidConfig {
                bits,
                calibration: Calibration::Quantile,
                ..config(9)
            };
            let index = PlaidIndex::build(&workload.documents[..24], cfg)?;
            let decoded = index
                .passages
                .iter()
                .map(|p| index.codec().decode(p))
                .collect::<Check<Vec<_>>>()?;
            for q in &workload.queries[..10] {
                for k in [1, 10, 50] {
                    let weights = Some([0.75, -1., 2.].as_slice());
                    let result = index.search(q, weights, PlaidParams::default(), k)?;
                    assert_eq!(
                        result.hits,
                        brute_force_top_k(q, &decoded, weights, false, k)?
                    );
                    assert_eq!(result.stats.decompressed_docs, 24);
                    assert_eq!(result.stats.pruning_ratio, 0.);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn index_certificate_uses_the_same_normalization_as_search_even_for_pruned_docs() -> Check<()> {
        let docs = [vec![vec![10., 0.]], vec![vec![0., 4.]], vec![vec![0., 0.]]];
        let index = PlaidIndex::build(
            &docs,
            PlaidConfig {
                l2_normalize: true,
                ..config(1)
            },
        )?;
        let q = [vec![3., 4.]];
        let weights = Some([2.].as_slice());
        let all = index.search(&q, weights, PlaidParams::default(), 5)?;
        let pruned = index.search(
            &q,
            weights,
            PlaidParams {
                n_cand2: 1,
                ..PlaidParams::default()
            },
            5,
        )?;
        assert_eq!(pruned.hits.len(), 1);
        for hit in all.hits {
            let cert = index.certificate(&q, weights, hit.doc_id)?;
            assert!(cert.verified());
            assert_eq!(cert.reconstructed_score, hit.score);
            assert_eq!(
                cert.exact_score,
                maxsim(&q, &docs[hit.doc_id], weights, true)?.score
            );
        }
        assert!(index.certificate(&q, None, 3).is_err());
        Ok(())
    }

    #[test]
    fn single_document_duplicate_tokens_and_oversized_k() -> Check<()> {
        let docs = [vec![vec![0.; 7]; 3]];
        let index = PlaidIndex::build(&docs, config(3))?;
        let r = index.search(&[vec![0.; 7]], None, PlaidParams::default(), usize::MAX)?;
        assert_eq!(
            r.hits,
            [Hit {
                doc_id: 0,
                score: 0.
            }]
        );
        assert_eq!(r.stats.decompressed_docs, 1);
        assert_eq!(r.stats.pruning_ratio, 0.);
        Ok(())
    }

    #[test]
    fn zero_k_skips_decompression() -> Check<()> {
        let r = axes_index()?.search(&[vec![1., 0.]], None, PlaidParams::default(), 0)?;
        assert!(r.hits.is_empty());
        assert_eq!(r.stats.decompressed_docs, 0);
        assert_eq!(r.stats.pruning_ratio, 1.);
        Ok(())
    }

    #[test]
    fn plaid_rejects_empty_or_inconsistent_corpora() {
        for docs in [
            vec![],
            vec![vec![]],
            vec![vec![vec![1.]], vec![]],
            vec![vec![vec![1.]], vec![vec![1., 2.]]],
            vec![vec![vec![f32::INFINITY]]],
        ] {
            assert!(PlaidIndex::build(&docs, config(1)).is_err());
        }
    }

    #[test]
    fn plaid_rejects_invalid_queries_weights_and_thresholds() -> Check<()> {
        let index = axes_index()?;
        let params = PlaidParams::default();
        for bad in [vec![], vec![vec![1.]], vec![vec![1., f32::NAN]]] {
            assert!(index.search(&bad, None, params, 5).is_err());
        }
        let q = [vec![1., 1.]];
        assert!(index.search(&q, Some(&[]), params, 5).is_err());
        assert!(index.search(&q, Some(&[f64::INFINITY]), params, 5).is_err());
        for t_cs in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(index
                .search(&q, None, PlaidParams { t_cs, ..params }, 5)
                .is_err());
        }
        Ok(())
    }

    #[test]
    fn generated_workload_is_reproducible_normalized_and_varies_by_seed() {
        let a = PlaidWorkload::generate(123);
        assert_eq!(a, PlaidWorkload::generate(123));
        assert_ne!(a, PlaidWorkload::generate(124));
        assert_eq!(a.documents.len(), 112);
        assert_eq!(a.queries.len(), 500);
        for row in a.documents.iter().chain(&a.queries).flatten() {
            assert!((dot(row, row) - 1.).abs() < 1e-6);
        }
    }

    #[test]
    fn parity_metrics_are_one_for_perfect_rankings_even_when_k_exceeds_n() -> Check<()> {
        let index = axes_index()?;
        let queries = [vec![vec![0., 1.]], vec![vec![1., 0.]]];
        let r = verify_plaid_recall_parity(&index, &queries, PlaidParams::default(), 9, 1.)?;
        assert!(r.passed);
        assert_eq!(
            (r.recall_at_k, r.mrr_at_k, r.ndcg_at_k, r.top1_agreement),
            (1., 1., 1., 1.)
        );
        assert_eq!((r.mean_score_error, r.max_score_error), (0., 0.));
        assert_eq!(
            (r.mean_stage1_pruning_ratio, r.mean_stage2_pruning_ratio),
            (0., 0.)
        );
        Ok(())
    }

    #[test]
    fn parity_uses_the_exact_winner_for_mrr_and_scores_the_same_document() -> Check<()> {
        // All three initial scores share one centroid. The last two values
        // land in the same bucket, so the exact winner falls to second.
        let docs = [0., 4., 5.].map(|x| vec![vec![x]]);
        let index = PlaidIndex::build(&docs, config(1))?;
        let q = [vec![vec![1.]]];
        let r = verify_plaid_recall_parity(&index, &q, PlaidParams::default(), 2, 1.)?;
        assert_eq!(r.recall_at_k, 1.);
        assert_eq!(r.ndcg_at_k, 1.);
        assert_eq!(r.top1_agreement, 0.);
        assert_eq!(r.mrr_at_k, 0.5);
        assert_eq!(r.mean_score_error, 0.5);
        assert_eq!(r.max_score_error, 0.625);
        let miss = verify_plaid_recall_parity(&index, &q, PlaidParams::default(), 1, 0.95)?;
        assert!(!miss.passed);
        assert_eq!(miss.mean_score_error, 0.375);
        assert_eq!(
            (miss.recall_at_k, miss.mrr_at_k, miss.ndcg_at_k),
            (0., 0., 0.)
        );
        Ok(())
    }

    #[test]
    fn parity_gate_counts_partial_lists_and_completely_pruned_queries() -> Check<()> {
        let index = axes_index()?;
        let q = [vec![vec![1., 0.]], vec![vec![0., 0.]]];
        let params = PlaidParams {
            t_cs: 0.5,
            n_cand2: 1,
            ..PlaidParams::default()
        };
        let r = verify_plaid_recall_parity(&index, &q, params, 2, 0.25)?;
        assert!(r.passed);
        assert_eq!(r.recall_at_k, 0.25);
        assert_eq!((r.top1_agreement, r.mrr_at_k), (0.5, 0.5));
        close(r.ndcg_at_k, 0.5 / (1. + 1. / 3_f64.log2()));
        close(r.mean_stage1_pruning_ratio, 5. / 6.);
        close(r.mean_stage2_pruning_ratio, 11. / 12.);
        Ok(())
    }

    #[test]
    fn parity_rejects_invalid_workloads_and_gates() -> Check<()> {
        let index = axes_index()?;
        let q = [vec![vec![1., 0.]]];
        let params = PlaidParams::default();
        assert!(verify_plaid_recall_parity(&index, &[], params, 1, 1.).is_err());
        assert!(verify_plaid_recall_parity(&index, &q, params, 0, 1.).is_err());
        for min in [-0.1, 1.1, f64::NAN] {
            assert!(verify_plaid_recall_parity(&index, &q, params, 1, min).is_err());
        }
        Ok(())
    }
}
