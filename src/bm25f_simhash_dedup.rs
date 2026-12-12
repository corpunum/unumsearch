// SPDX-License-Identifier: Apache-2.0
//! Immutable BM25F postings, weighted rank fusion and token fingerprint grouping.
//! All ranks are one-based. Document IDs must be unique within a corpus.

use crate::hybrid_rank_verify::tokenize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct FieldDocument {
    pub doc_id: u64,
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct FieldSpec {
    pub weight: f64,
    pub b: f64,
}

#[derive(Debug, Clone)]
pub struct Bm25fParams {
    pub k1: f64,
    pub fields: BTreeMap<String, FieldSpec>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Bm25fError {
    InvalidK1,
    InvalidWeight(String),
    InvalidB(String),
    InvalidRrfK,
    DuplicateDocument(u64),
    MissingFingerprint(u64),
    FusionOverflow(u64),
}

impl std::fmt::Display for Bm25fError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Bm25fError {}

fn validate_weight(name: &str, weight: f64) -> Result<(), Bm25fError> {
    if !weight.is_finite() || weight < 0. {
        return Err(Bm25fError::InvalidWeight(name.into()));
    }
    Ok(())
}

impl Bm25fParams {
    pub fn validate(&self) -> Result<(), Bm25fError> {
        if !self.k1.is_finite() || self.k1 < 0. {
            return Err(Bm25fError::InvalidK1);
        }
        for (name, spec) in &self.fields {
            validate_weight(name, spec.weight)?;
            if !(0. ..=1.).contains(&spec.b) {
                return Err(Bm25fError::InvalidB(name.clone()));
            }
        }
        Ok(())
    }
}

/// Unseen terms and inconsistent counts have no contribution.
pub fn idf(num_docs: usize, df: usize) -> f64 {
    if df == 0 || df > num_docs {
        return 0.;
    }
    (((num_docs - df) as f64 + 0.5) / (df as f64 + 0.5)).ln_1p()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoredDoc {
    pub doc_id: u64,
    pub score: f64,
}

// Store tf_eff in units of the largest matching weight or k1. Scaling both
// sides of the saturation ratio prevents overflow even for f64::MAX boosts.
struct Frequency {
    scale: f64,
    scaled_tf: f64,
}

impl Frequency {
    fn add(&mut self, weight: f64, tf: usize, norm: f64) {
        if weight > self.scale {
            self.scaled_tf *= self.scale / weight;
            self.scale = weight;
        }
        self.scaled_tf += (weight / self.scale) * tf as f64 / norm;
    }
    fn saturation(&self, k1: f64) -> f64 {
        if k1 == 0. {
            1.
        } else {
            self.scaled_tf / (k1 / self.scale + self.scaled_tf)
        }
    }
}

#[derive(Debug)]
pub struct Bm25fIndex {
    averages: BTreeMap<String, f64>,
    postings: BTreeMap<String, Vec<ScoredDoc>>,
    fingerprints: BTreeMap<u64, u64>,
}

impl Bm25fIndex {
    /// Missing fields count as empty in averages across all documents.
    /// Only positive-weight fields participate in df and fingerprints. Each
    /// token occurrence has one SimHash vote regardless of its field boost.
    pub fn new(docs: &[FieldDocument], params: &Bm25fParams) -> Result<Self, Bm25fError> {
        params.validate()?;
        let mut totals = BTreeMap::<&str, usize>::new();
        let mut corpus = BTreeMap::new();
        for doc in docs {
            let mut fields = Vec::new();
            for (name, text) in &doc.fields {
                if let Some(spec) = params.fields.get(name) {
                    let tokens = tokenize(text);
                    *totals.entry(name).or_default() += tokens.len();
                    if spec.weight > 0. && !tokens.is_empty() {
                        fields.push((name, spec, tokens));
                    }
                }
            }
            if corpus.insert(doc.doc_id, fields).is_some() {
                return Err(Bm25fError::DuplicateDocument(doc.doc_id));
            }
        }
        let averages: BTreeMap<_, _> = params
            .fields
            .keys()
            .map(|name| {
                let total = totals.get(name.as_str()).copied().unwrap_or_default();
                (name.clone(), total as f64 / docs.len().max(1) as f64)
            })
            .collect();

        let mut postings = BTreeMap::<String, Vec<ScoredDoc>>::new();
        let mut fingerprints = BTreeMap::new();
        for (doc_id, fields) in corpus {
            let mut terms = BTreeMap::new();
            let mut votes = Vec::new();
            for (name, spec, tokens) in fields {
                // A nonempty field necessarily has a positive corpus average.
                let norm = 1. - spec.b + spec.b * (tokens.len() as f64 / averages[name]);
                let mut counts = BTreeMap::<String, usize>::new();
                for token in tokens {
                    *counts.entry(token).or_default() += 1;
                }
                for (term, tf) in counts {
                    votes.push((term.clone(), tf as f64));
                    terms
                        .entry(term)
                        .or_insert(Frequency {
                            scale: params.k1,
                            scaled_tf: 0.,
                        })
                        .add(spec.weight, tf, norm);
                }
            }
            fingerprints.insert(doc_id, simhash_64_weighted(&votes));
            for (term, freq) in terms {
                postings.entry(term).or_default().push(ScoredDoc {
                    doc_id,
                    score: freq.saturation(params.k1),
                });
            }
        }
        for hits in postings.values_mut() {
            let idf = idf(docs.len(), hits.len());
            for hit in hits {
                hit.score *= idf;
            }
        }
        Ok(Self {
            averages,
            postings,
            fingerprints,
        })
    }

    pub fn num_docs(&self) -> usize {
        self.fingerprints.len()
    }
    pub fn avgdl(&self, field: &str) -> f64 {
        self.averages.get(field).copied().unwrap_or_default()
    }
    /// Counts documents once per already-tokenized term, even across fields.
    pub fn df(&self, term: &str) -> usize {
        self.postings.get(term).map_or(0, Vec::len)
    }
    pub fn fingerprints(&self) -> &BTreeMap<u64, u64> {
        &self.fingerprints
    }

    /// Return matches only, counting repeated query terms as repeated contributions.
    pub fn score_query(&self, query: &str) -> Vec<ScoredDoc> {
        let mut scores = BTreeMap::<u64, f64>::new();
        for term in tokenize(query) {
            if let Some(hits) = self.postings.get(&term) {
                for hit in hits {
                    *scores.entry(hit.doc_id).or_default() += hit.score;
                }
            }
        }
        let mut ranked: Vec<_> = scores
            .into_iter()
            .map(|(doc_id, score)| ScoredDoc { doc_id, score })
            .collect();
        ranked.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
        ranked
    }

    /// Fuse the query ranking with other lists over the same corpus.
    pub fn rank_and_deduplicate(
        &self,
        query: &str,
        bm25f_weight: f64,
        extra: &[RankedList],
        k_rrf: f64,
        max_hamming: u32,
    ) -> Result<RankedDedupResult, Bm25fError> {
        let bm25f = self.score_query(query);
        let lexical = RankedList {
            name: "bm25f".into(),
            weight: bm25f_weight,
            doc_ids: bm25f.iter().map(|hit| hit.doc_id).collect(),
        };
        let fused = fuse(extra.iter().chain([&lexical]).collect(), k_rrf)?;
        let kept = deduplicate_ranked(&fused, &self.fingerprints, max_hamming)?;
        Ok(RankedDedupResult { bm25f, fused, kept })
    }
}

#[derive(Debug, Clone)]
pub struct RankedList {
    pub name: String,
    pub weight: f64,
    pub doc_ids: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FusedHit {
    pub doc_id: u64,
    pub score: f64,
    pub list_hits: usize,
    pub best_rank: usize,
}

/// Accumulate by name, weight, then ID sequence for permutation-independent
/// rounding. Zero-weight lists still count for membership and tie breaking.
/// Duplicate entries consume rank positions but contribute only once.
pub fn rrf(lists: &[RankedList], k_rrf: f64) -> Result<Vec<FusedHit>, Bm25fError> {
    fuse(lists.iter().collect(), k_rrf)
}

fn fuse(mut lists: Vec<&RankedList>, k: f64) -> Result<Vec<FusedHit>, Bm25fError> {
    if !k.is_finite() || k <= 0. {
        return Err(Bm25fError::InvalidRrfK);
    }
    lists.sort_unstable_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.weight.total_cmp(&b.weight))
            .then_with(|| a.doc_ids.cmp(&b.doc_ids))
    });
    let mut scores = BTreeMap::new();
    for list in lists {
        validate_weight(&list.name, list.weight)?;
        let mut seen = BTreeSet::new();
        for (i, &doc_id) in list.doc_ids.iter().enumerate() {
            if !seen.insert(doc_id) {
                continue;
            }
            let rank = i + 1;
            let hit = scores.entry(doc_id).or_insert(FusedHit {
                doc_id,
                score: 0.,
                list_hits: 0,
                best_rank: rank,
            });
            hit.score += list.weight / (k + rank as f64);
            if !hit.score.is_finite() {
                return Err(Bm25fError::FusionOverflow(doc_id));
            }
            hit.list_hits += 1;
            hit.best_rank = hit.best_rank.min(rank);
        }
    }
    let mut hits: Vec<_> = scores.into_values().collect();
    hits.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(b.list_hits.cmp(&a.list_hits))
            .then(a.best_rank.cmp(&b.best_rank))
            .then(a.doc_id.cmp(&b.doc_id))
    });
    Ok(hits)
}

// FNV-1a on UTF-8 bytes followed by the SplitMix64 finalizer.
fn token_hash(token: &str) -> u64 {
    let mut x = 0xcbf29ce484222325u64;
    for byte in token.bytes() {
        x = (x ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// One vote per occurrence. Tied bits are clear, including all bits for empty input.
pub fn simhash_64(tokens: &[String]) -> u64 {
    fingerprint(tokens.iter().map(|t| (t.as_str(), 1.)).collect())
}

/// Only finite positive weights vote. Equal tokens vote in ascending weight
/// order. A bit is set only for a strictly positive balance.
pub fn simhash_64_weighted(tokens: &[(String, f64)]) -> u64 {
    fingerprint(
        tokens
            .iter()
            .filter(|(_, w)| w.is_finite() && *w > 0.)
            .map(|(t, w)| (t.as_str(), *w))
            .collect(),
    )
}

fn fingerprint(mut votes: Vec<(&str, f64)>) -> u64 {
    votes.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.total_cmp(&b.1)));
    let max = votes.iter().map(|v| v.1).fold(0., f64::max);
    let scale = if max >= f64::MAX / votes.len().max(1) as f64 {
        max
    } else {
        1.
    };
    let mut bits = [0.; 64];
    for (token, weight) in votes {
        let hash = token_hash(token);
        let vote = weight / scale;
        for (i, bit) in bits.iter_mut().enumerate() {
            if hash & (1 << i) != 0 {
                *bit += vote;
            } else {
                *bit -= vote;
            }
        }
    }
    bits.iter()
        .enumerate()
        .fold(0, |hash, (i, &v)| hash | (u64::from(v > 0.) << i))
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[derive(Debug, PartialEq)]
pub struct CollapsedHit {
    pub hit: FusedHit,
    pub rank: usize,
    pub distance: u32,
}

#[derive(Debug, PartialEq)]
pub struct Representative {
    pub hit: FusedHit,
    pub rank: usize,
    pub duplicates: Vec<CollapsedHit>,
}

#[derive(Debug, PartialEq)]
pub struct RankedDedupResult {
    pub bm25f: Vec<ScoredDoc>,
    pub fused: Vec<FusedHit>,
    pub kept: Vec<Representative>,
}

/// Compare only to earlier representatives. Choose the closest within the
/// inclusive threshold, then the earliest rank. Preserve original fused ranks.
pub fn deduplicate_ranked(
    hits: &[FusedHit],
    hashes: &BTreeMap<u64, u64>,
    max_hamming: u32,
) -> Result<Vec<Representative>, Bm25fError> {
    let mut kept: Vec<Representative> = Vec::new();
    let mut exemplars = Vec::new();
    for (i, &hit) in hits.iter().enumerate() {
        let rank = i + 1;
        let &hash = hashes
            .get(&hit.doc_id)
            .ok_or(Bm25fError::MissingFingerprint(hit.doc_id))?;
        let closest = exemplars
            .iter()
            .enumerate()
            .map(|(j, &other)| (hamming_distance(hash, other), j))
            .min();
        if let Some((distance, j)) = closest.filter(|&(d, _)| d <= max_hamming) {
            kept[j].duplicates.push(CollapsedHit {
                hit,
                rank,
                distance,
            });
        } else {
            exemplars.push(hash);
            kept.push(Representative {
                hit,
                rank,
                duplicates: Vec::new(),
            });
        }
    }
    Ok(kept)
}

#[derive(Debug, PartialEq, Eq)]
pub struct SimHashCluster {
    pub canonical_id: u64,
    pub members: Vec<u64>,
}

fn root(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

/// Single linkage over unranked (unique document ID, fingerprint) pairs.
/// Components and their members are sorted by ID, canonical member first.
/// Uses quadratic pair comparisons and linear auxiliary space.
pub fn cluster_simhash(pairs: &[(u64, u64)], max_hamming: u32) -> Vec<SimHashCluster> {
    let mut sorted = pairs.to_vec();
    sorted.sort_unstable();
    let mut parent: Vec<_> = (0..sorted.len()).collect();
    for (i, &(_, hash)) in sorted.iter().enumerate() {
        for (j, &(_, other)) in sorted[..i].iter().enumerate() {
            if hamming_distance(hash, other) <= max_hamming {
                let a = root(&mut parent, i);
                let b = root(&mut parent, j);
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut groups = BTreeMap::<u64, Vec<u64>>::new();
    for (i, &(id, _)) in sorted.iter().enumerate() {
        groups
            .entry(sorted[root(&mut parent, i)].0)
            .or_default()
            .push(id);
    }
    groups
        .into_iter()
        .map(|(canonical_id, members)| SimHashCluster {
            canonical_id,
            members,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(doc_id: u64, title: &str, body: &str) -> FieldDocument {
        FieldDocument {
            doc_id,
            fields: BTreeMap::from([("title".into(), title.into()), ("body".into(), body.into())]),
        }
    }
    fn params() -> Bm25fParams {
        Bm25fParams {
            k1: 1.5,
            fields: BTreeMap::from([
                ("title".into(), FieldSpec { weight: 3., b: 0.5 }),
                (
                    "body".into(),
                    FieldSpec {
                        weight: 1.,
                        b: 0.75,
                    },
                ),
            ]),
        }
    }
    fn list(name: &str, weight: f64, ids: &[u64]) -> RankedList {
        RankedList {
            name: name.into(),
            weight,
            doc_ids: ids.to_vec(),
        }
    }
    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-14, "{actual} vs {expected}");
    }

    #[test]
    fn idf_boundaries_and_monotonicity() {
        for (n, df) in [(0, 0), (0, 1), (1, 0), (2, 3)] {
            assert_eq!(idf(n, df), 0.);
        }
        close(idf(1, 1), (4f64 / 3.).ln());
        close(idf(10, 10), (22f64 / 21.).ln());
        assert!(idf(10, 10) > 0.);
        for df in 1..10 {
            assert!(idf(10, df) > idf(10, df + 1));
        }
    }

    #[test]
    fn exact_cross_field_saturation() {
        let docs = [doc(1, "rust rust", "rust a b c"), doc(2, "", "d e")];
        let index = Bm25fIndex::new(&docs, &params()).unwrap();
        assert_eq!(index.num_docs(), 2);
        assert_eq!(index.avgdl("title"), 1.);
        assert_eq!(index.avgdl("body"), 3.);
        assert_eq!(index.df("rust"), 1);
        // Title contributes 6/1.5 and body contributes 1/1.25.
        let mut f = Frequency {
            scale: 1.5,
            scaled_tf: 0.,
        };
        f.add(3., 2, 1.5);
        f.add(1., 1, 1.25);
        close(f.scale * f.scaled_tf, 4.8);
        let score = 2f64.ln() * 4.8 / 6.3;
        close(index.score_query("Rust")[0].score, score);
        close(index.score_query("rust Rust")[0].score, 2. * score);
    }

    #[test]
    fn boost_and_independent_normalization() {
        let docs = [doc(3, "x", ""), doc(1, "", "x"), doc(2, "", "x y z")];
        let mut p = params();
        p.fields.get_mut("body").unwrap().b = 0.;
        let hits = Bm25fIndex::new(&docs, &p).unwrap().score_query("x");
        assert_eq!(hits[0].doc_id, 3);
        assert!(hits[0].score > hits[1].score);
        assert_eq!(hits[1].score, hits[2].score);
        p.fields.get_mut("body").unwrap().b = 1.;
        let full = Bm25fIndex::new(&docs, &p).unwrap().score_query("x");
        assert_eq!(full[0], hits[0]);
        close(full[1].score, idf(3, 3) / (1. + 1.5 * 0.75));
        close(full[2].score, idf(3, 3) / (1. + 1.5 * 2.25));
    }

    #[test]
    fn empty_missing_and_disabled_fields() {
        let mut p = params();
        p.k1 = 0.;
        p.fields.get_mut("title").unwrap().weight = 0.;
        p.fields
            .insert("missing".into(), FieldSpec { weight: 1., b: 1. });
        let empty = Bm25fIndex::new(&[], &p).unwrap();
        assert_eq!(empty.avgdl("body"), 0.);
        assert!(empty.score_query("x").is_empty());
        let index =
            Bm25fIndex::new(&[doc(2, "x", ""), doc(3, "", "x x"), doc(4, "", "x")], &p).unwrap();
        assert_eq!(index.avgdl("missing"), 0.);
        assert_eq!(index.fingerprints()[&2], 0);
        assert_eq!(index.df("x"), 2);
        assert!(index.score_query("unknown").is_empty());
        assert!(index.score_query("").is_empty());
        assert_eq!(
            index.score_query("x"),
            [3, 4].map(|doc_id| ScoredDoc {
                doc_id,
                score: idf(3, 2)
            })
        );
    }

    #[test]
    fn frequency_and_weight_increase_score() {
        for field in ["title", "body"] {
            let mut p = params();
            let score = |text: &str, p: &Bm25fParams| {
                let mut d = doc(1, "", "");
                d.fields.insert(field.into(), text.into());
                Bm25fIndex::new(&[d], p).unwrap().score_query("x")[0].score
            };
            let baseline = score("x y", &p);
            assert!(score("x x", &p) > baseline);
            p.fields.get_mut(field).unwrap().weight *= 2.;
            assert!(score("x y", &p) > baseline);
            p.k1 = f64::MAX;
            p.fields.get_mut(field).unwrap().weight = f64::MAX;
            close(score("x x", &p), idf(1, 1) * 2. / 3.);
        }
    }

    #[test]
    fn insertion_independent_identifier_ties() {
        let mut docs = [doc(9, "HTTPServer", ""), doc(2, "HTTPServer", "")];
        let rank = |docs: &[FieldDocument]| {
            Bm25fIndex::new(docs, &params())
                .unwrap()
                .score_query("http_server")
        };
        let hits = rank(&docs);
        assert_eq!(hits[0].doc_id, 2);
        assert_eq!(hits[0].score.to_bits(), hits[1].score.to_bits());
        docs.reverse();
        assert_eq!(hits, rank(&docs));
        assert!(matches!(
            Bm25fIndex::new(&[docs[0].clone(), docs[0].clone()], &params()),
            Err(Bm25fError::DuplicateDocument(2))
        ));
    }

    #[test]
    fn invalid_parameters() {
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1] {
            let mut p = params();
            p.k1 = n;
            assert_eq!(p.validate(), Err(Bm25fError::InvalidK1));
            p.k1 = 1.;
            p.fields.get_mut("body").unwrap().weight = n;
            assert_eq!(p.validate(), Err(Bm25fError::InvalidWeight("body".into())));
            assert_eq!(
                rrf(&[list("a", n, &[])], 1.),
                Err(Bm25fError::InvalidWeight("a".into()))
            );
            assert_eq!(rrf(&[], n), Err(Bm25fError::InvalidRrfK));
        }
        for b in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.1, 1.01] {
            let mut p = params();
            p.fields.get_mut("body").unwrap().b = b;
            assert_eq!(p.validate(), Err(Bm25fError::InvalidB("body".into())));
        }
        assert_eq!(rrf(&[], 0.), Err(Bm25fError::InvalidRrfK));
        assert!(rrf(&[], 1.).unwrap().is_empty());
    }

    #[test]
    fn fusion_preserves_original_ranks_and_rewards_promotion() {
        let mut lists = [list("a", 2., &[1, 1, 2]), list("b", 3., &[2, 1])];
        let hits = rrf(&lists, 1.).unwrap();
        assert_eq!(
            hits[0],
            FusedHit {
                doc_id: 1,
                score: 2.,
                list_hits: 2,
                best_rank: 1
            }
        );
        assert_eq!(hits[1].score, 2. / 4. + 3. / 2.);
        lists[0].doc_ids.swap(0, 2);
        let promoted = rrf(&lists, 1.).unwrap();
        assert_eq!(promoted[0].doc_id, 2);
        assert!(promoted[0].score > hits[1].score);
    }

    #[test]
    fn fusion_tie_hierarchy_and_permutations() {
        let symmetric = [list("a", 1., &[2, 1]), list("b", 1., &[1, 2])];
        let hits = rrf(&symmetric, 60.).unwrap();
        assert_eq!(hits[0].doc_id, 1);
        assert_eq!(hits[0].score, hits[1].score);
        assert_eq!(
            hits,
            rrf(&[symmetric[1].clone(), symmetric[0].clone()], 60.).unwrap()
        );
        // All targets score 0.5. ID 9 has two hits, ID 1 ranks third.
        let mut lists = [
            list("a", 1., &[4]),
            list("b", 1., &[3]),
            list("c", 2., &[20, 20, 1]),
            list("d", 1., &[20, 20, 9]),
            list("e", 1., &[20, 20, 9]),
        ];
        let ranked = rrf(&lists, 1.).unwrap();
        assert_eq!(
            ranked.iter().map(|h| h.doc_id).collect::<Vec<_>>(),
            [20, 9, 3, 4, 1]
        );
        lists.reverse();
        assert_eq!(ranked, rrf(&lists, 1.).unwrap());
        let mut same_name = [
            list("a", 1e16, &[1]),
            list("a", 1., &[1]),
            list("a", 1., &[1]),
        ];
        let score = rrf(&same_name, 1.).unwrap()[0].score;
        same_name.reverse();
        assert_eq!(
            score.to_bits(),
            rrf(&same_name, 1.).unwrap()[0].score.to_bits()
        );
    }

    #[test]
    fn fingerprint_votes_are_repeatable() {
        assert_eq!(simhash_64(&[]), 0);
        assert_eq!(simhash_64_weighted(&[]), 0);
        assert_eq!(hamming_distance(0, u64::MAX), 64);
        let a = simhash_64(&tokenize("alpha"));
        let b = simhash_64(&tokenize("beta"));
        assert_eq!(simhash_64(&tokenize("beta alpha")), a & b);
        assert_eq!(simhash_64(&tokenize("alpha beta alpha")), a);
        let mut votes = [
            ("alpha".into(), 0.25),
            ("beta".into(), 1.),
            ("alpha".into(), 0.8),
            ("bad".into(), f64::NAN),
        ];
        for _ in 0..8 {
            assert_eq!(simhash_64_weighted(&votes), a);
            votes.rotate_left(1);
        }
        assert_eq!(
            simhash_64_weighted(&[("beta".into(), f64::MAX), ("alpha".into(), f64::MAX)]),
            a & b
        );
    }

    #[test]
    fn exact_duplicates_at_zero_and_unrelated_text() {
        let docs = [
            doc(9, "", "parse input buffer data"),
            doc(3, "", "parse input buffer data"),
            doc(1, "", "winter mountain snow landscape"),
        ];
        let index = Bm25fIndex::new(&docs, &params()).unwrap();
        let h = index.fingerprints();
        assert_eq!(hamming_distance(h[&3], h[&9]), 0);
        assert!(hamming_distance(h[&3], h[&1]) > 16);
        assert_eq!(
            cluster_simhash(&[(9, h[&9]), (3, h[&3]), (1, h[&1])], 6).len(),
            2
        );
        let result = index
            .rank_and_deduplicate("parse", 1., &[list("external", 2., &[9, 1])], 60., 0)
            .unwrap();
        assert_eq!(result.kept.len(), 2);
        assert_eq!(result.kept[0].hit.doc_id, 9);
        assert_eq!(result.kept[0].duplicates[0].hit.doc_id, 3);
        assert_eq!(result.kept[0].duplicates[0].distance, 0);
        assert_eq!(result.kept[1].hit.doc_id, 1);
        assert_eq!(
            index.rank_and_deduplicate("parse", 1., &[list("bad", 1., &[42])], 60., 0),
            Err(Bm25fError::MissingFingerprint(42))
        );
    }

    #[test]
    fn minor_comment_change_preserves_rank_and_provenance() {
        let source = "fn collect_values(input: &[usize], limit: usize) -> Vec<usize> {
            let mut values = Vec::new();
            for item in input.iter().copied() {
                if item < limit && !values.contains(&item) { values.push(item); }
            }
            values.sort_unstable();
            values
        } // ascending";
        let docs = [
            doc(5, "", source),
            doc(2, "", &source.replace("ascending", "ordered")),
            doc(8, "", "values sunset ocean coral"),
        ];
        let index = Bm25fIndex::new(&docs, &params()).unwrap();
        let h = index.fingerprints();
        let distance = hamming_distance(h[&5], h[&2]);
        assert!((1..=6).contains(&distance), "{distance}");
        let pipeline = || {
            index
                .rank_and_deduplicate("values", 1., &[list("symbols", 5., &[5, 8, 2])], 60., 6)
                .unwrap()
        };
        let result = pipeline();
        assert_eq!(result, pipeline());
        assert_eq!(result.kept.len(), 2);
        assert_eq!(result.kept[0].hit.doc_id, 5);
        assert_eq!(result.kept[1].hit.doc_id, 8);
        assert_eq!(
            result.kept[0].duplicates,
            [CollapsedHit {
                hit: result.fused[2],
                rank: 3,
                distance
            }]
        );
        assert_eq!(result.fused[2].doc_id, 2);
    }

    #[test]
    fn greedy_uses_closest_then_earliest_exemplar() {
        let hashes = BTreeMap::from([(8, 0), (2, 15), (3, 7), (4, 5)]);
        let hits = rrf(&[list("a", 1., &[8, 2, 3, 4])], 1.).unwrap();
        let kept = deduplicate_ranked(&hits, &hashes, 2).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(
            kept[0].duplicates,
            [CollapsedHit {
                hit: hits[3],
                rank: 4,
                distance: 2
            }]
        );
        assert_eq!(
            kept[1].duplicates,
            [CollapsedHit {
                hit: hits[2],
                rank: 3,
                distance: 1
            }]
        );
    }

    #[test]
    fn transitive_linkage_is_distinct_from_greedy() {
        let mut pairs = [(9, 0), (7, 1), (3, 3), (4, u64::MAX)];
        let clusters = cluster_simhash(&pairs, 1);
        assert_eq!(
            clusters,
            [
                SimHashCluster {
                    canonical_id: 3,
                    members: vec![3, 7, 9]
                },
                SimHashCluster {
                    canonical_id: 4,
                    members: vec![4]
                }
            ]
        );
        pairs.reverse();
        assert_eq!(clusters, cluster_simhash(&pairs, 1));
        assert!(cluster_simhash(&[], 1).is_empty());
        assert_eq!(cluster_simhash(&pairs, 64).len(), 1);
        let hits = rrf(&[list("a", 1., &[9, 7, 3, 4])], 1.).unwrap();
        let kept = deduplicate_ranked(&hits, &pairs.into(), 1).unwrap();
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[1].rank, 3);
        assert_eq!(kept[1].hit.doc_id, 3);
    }
}
