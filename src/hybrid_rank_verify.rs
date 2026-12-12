// SPDX-License-Identifier: Apache-2.0
//! In-memory reference ranking and mutation checks. Paths are opaque strings.
//! BM25 uses body tokens, counting each query token occurrence. Literal matches
//! use Unicode lowercase and non-overlapping occurrences. Path rank favors
//! matching components nearest the filename. All ranks start at one.

use crate::trigram::{extract, Tri};
use std::collections::{BTreeMap, BTreeSet};

pub type DocId = u64;
type Generation = (DocId, u64);
type Postings<T> = BTreeMap<T, BTreeSet<Generation>>;
type Scores = BTreeMap<DocId, f64>;
type Check<T> = Result<T, &'static str>;

#[derive(Debug, Clone, Copy)]
pub struct Params {
    pub k1: f64,
    pub b: f64,
    pub k_rrf: f64,
    /// BM25, literal, path. Zero disables a channel.
    pub weights: [f64; 3],
}

impl Default for Params {
    fn default() -> Self {
        Self {
            k1: 1.2,
            b: 0.75,
            k_rrf: 60.,
            weights: [1.; 3],
        }
    }
}

impl Params {
    fn validate(self) -> Check<()> {
        if !self.k1.is_finite()
            || self.k1 < 0.
            || !(0.0..=1.0).contains(&self.b)
            || !self.k_rrf.is_finite()
            || self.k_rrf <= 0.
            || self.weights.iter().any(|w| !w.is_finite() || *w < 0.)
        {
            return Err("invalid BM25 or RRF parameters");
        }
        Ok(())
    }
}

/// Split identifiers at punctuation, lower-to-upper transitions and acronym
/// boundaries such as HTTP|Server. Lowercase only after finding boundaries.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let mut chars = word.char_indices().peekable();
        let mut start = 0;
        let mut prev = None;
        while let Some((i, c)) = chars.next() {
            if c.is_uppercase()
                && prev.is_some_and(|p: char| {
                    p.is_lowercase()
                        || p.is_numeric()
                        || (p.is_uppercase()
                            && chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
                })
            {
                tokens.push(word[start..i].to_lowercase());
                start = i;
            }
            prev = Some(c);
        }
        if !word.is_empty() {
            tokens.push(word[start..].to_lowercase());
        }
    }
    tokens
}

#[derive(Debug, PartialEq)]
pub struct Hit {
    pub doc_id: DocId,
    pub score: f64,
}

fn ranked(scores: Scores) -> Vec<Hit> {
    let mut hits: Vec<_> = scores
        .into_iter()
        .map(|(doc_id, score)| Hit { doc_id, score })
        .collect();
    hits.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
    hits
}

/// Fuse three ordered lists of distinct IDs. Missing IDs contribute zero.
pub fn rrf(lists: [&[DocId]; 3], params: Params) -> Check<Vec<Hit>> {
    params.validate()?;
    let mut scores = Scores::new();
    for (list, weight) in lists.into_iter().zip(params.weights) {
        let mut seen = BTreeSet::new();
        for (i, &id) in list.iter().enumerate() {
            if !seen.insert(id) {
                return Err("duplicate ID in rank list");
            }
            if weight > 0. {
                let score = scores.entry(id).or_default();
                *score += weight / (params.k_rrf + (i + 1) as f64);
                if !score.is_finite() {
                    return Err("RRF overflow");
                }
            }
        }
    }
    Ok(ranked(scores))
}

fn grams(text: &str) -> impl Iterator<Item = Tri> {
    let mut out = Vec::new();
    extract(text.as_bytes(), &mut out);
    out.into_iter().map(|(tri, _)| tri)
}

#[derive(PartialEq)]
struct Document {
    path: String,
    body: String,
    folded: String,
    tf: BTreeMap<String, usize>,
    len: usize,
}

#[derive(Default)]
pub struct Index {
    serial: u64,
    live: BTreeMap<DocId, Generation>,
    dead: BTreeSet<Generation>,
    docs: BTreeMap<Generation, Document>,
    terms: Postings<String>,
    trigrams: Postings<Tri>,
    df: BTreeMap<String, usize>,
    total_len: usize,
}

impl Index {
    pub fn doc_count(&self) -> usize {
        self.live.len()
    }
    pub fn avg_doc_len(&self) -> f64 {
        self.total_len as f64 / self.doc_count().max(1) as f64
    }
    /// Document frequency of an already normalized token.
    pub fn df(&self, term: &str) -> usize {
        self.df.get(term).copied().unwrap_or_default()
    }
    pub fn tombstones(&self) -> usize {
        self.dead.len()
    }

    pub fn insert(&mut self, id: DocId, path: &str, body: &str) -> Check<()> {
        if self.live.contains_key(&id) {
            return Err("duplicate live ID");
        }
        self.serial += 1;
        let key = (id, self.serial);
        let tokens = tokenize(body);
        let len = tokens.len();
        let mut tf = BTreeMap::new();
        for token in tokens {
            *tf.entry(token).or_default() += 1;
        }
        for term in tf.keys() {
            self.terms.entry(term.clone()).or_default().insert(key);
            *self.df.entry(term.clone()).or_default() += 1;
        }
        let folded = body.to_lowercase();
        for tri in grams(&folded) {
            self.trigrams.entry(tri).or_default().insert(key);
        }
        self.total_len += len;
        self.docs.insert(
            key,
            Document {
                path: path.into(),
                body: body.into(),
                folded,
                tf,
                len,
            },
        );
        self.live.insert(id, key);
        Ok(())
    }

    pub fn delete(&mut self, id: DocId) -> Check<()> {
        let key = self.live.remove(&id).ok_or("missing live ID")?;
        self.dead.insert(key);
        let doc = &self.docs[&key];
        self.total_len -= doc.len;
        for term in doc.tf.keys() {
            let count = self.df.get_mut(term).unwrap();
            *count -= 1;
            if *count == 0 {
                self.df.remove(term);
            }
        }
        Ok(())
    }

    pub fn update(&mut self, id: DocId, path: &str, body: &str) -> Check<()> {
        self.delete(id)?;
        self.insert(id, path, body)
    }

    /// Collect at most limit obsolete generations, including their postings.
    pub fn compact_partial(&mut self, limit: usize) {
        for _ in 0..limit {
            let Some(key) = self.dead.pop_first() else {
                break;
            };
            let doc = self.docs.remove(&key).unwrap();
            for term in doc.tf.keys() {
                let posting = self.terms.get_mut(term).unwrap();
                posting.remove(&key);
                if posting.is_empty() {
                    self.terms.remove(term);
                }
            }
            for tri in grams(&doc.folded) {
                let posting = self.trigrams.get_mut(&tri).unwrap();
                posting.remove(&key);
                if posting.is_empty() {
                    self.trigrams.remove(&tri);
                }
            }
        }
    }

    pub fn compact(&mut self) {
        self.compact_partial(self.dead.len());
        self.total_len = 0;
        self.df.clear();
        for doc in self.docs.values() {
            self.total_len += doc.len;
            for term in doc.tf.keys() {
                *self.df.entry(term.clone()).or_default() += 1;
            }
        }
    }

    pub fn bm25(&self, query: &str, p: Params) -> Check<Vec<Hit>> {
        p.validate()?;
        let mut scores = Scores::new();
        for term in tokenize(query) {
            let df = self.df(&term);
            if df == 0 {
                continue;
            }
            let idf = (((self.doc_count() - df) as f64 + 0.5) / (df as f64 + 0.5)).ln_1p();
            for &key in &self.terms[&term] {
                if self.live.get(&key.0) != Some(&key) {
                    continue;
                }
                let doc = &self.docs[&key];
                let tf = doc.tf[&term] as f64;
                let norm = 1. - p.b + p.b * (doc.len as f64 / self.avg_doc_len());
                // Scale both sides to avoid overflow for very large k1.
                let scale = p.k1.max(1.);
                let saturation = tf * ((p.k1 + 1.) / scale) / (tf / scale + (p.k1 / scale) * norm);
                *scores.entry(key.0).or_default() += idf * saturation;
            }
        }
        Ok(ranked(scores))
    }

    fn literal(&self, q: &str) -> Vec<Hit> {
        let mut scores = Scores::new();
        let mut lists = Vec::new();
        for tri in grams(q) {
            let Some(list) = self.trigrams.get(&tri) else {
                return vec![];
            };
            lists.push(list);
        }
        let mut check = |key: Generation| {
            if self.live.get(&key.0) == Some(&key) && lists.iter().all(|list| list.contains(&key)) {
                let count = self.docs[&key].folded.matches(q).count();
                if count > 0 {
                    scores.insert(key.0, count as f64);
                }
            }
        };
        if let Some(shortest) = lists.iter().min_by_key(|list| list.len()) {
            for &key in *shortest {
                check(key);
            }
        } else {
            for &key in self.live.values() {
                check(key);
            }
        }
        ranked(scores)
    }

    pub fn search(&self, query: &str, p: Params, k: usize) -> Check<Vec<Hit>> {
        let lexical = self.bm25(query, p)?;
        if query.is_empty() || k == 0 {
            return Ok(vec![]);
        }
        let q = query.to_lowercase();
        let paths = self
            .live
            .iter()
            .filter_map(|(&id, key)| {
                self.docs[key]
                    .path
                    .rsplit(['/', '\\'])
                    .position(|part| part.to_lowercase().contains(&q))
                    .map(|depth| (id, 1. / (depth + 1) as f64))
            })
            .collect();
        let ids = [lexical, self.literal(&q), ranked(paths)]
            .map(|hits| hits.into_iter().map(|h| h.doc_id).collect::<Vec<_>>());
        let mut result = rrf(ids.each_ref().map(Vec::as_slice), p)?;
        result.truncate(k);
        Ok(result)
    }
}

/// Graded relevance for the entire judged corpus. Missing IDs have grade zero.
pub type Judgments = BTreeMap<DocId, u8>;

fn grades<'a>(
    ids: &'a [DocId],
    relevance: &'a Judgments,
    k: usize,
) -> impl Iterator<Item = u8> + 'a {
    let mut seen = BTreeSet::new();
    ids.iter().take(k).map(move |id| {
        if seen.insert(id) {
            relevance.get(id).copied().unwrap_or(0)
        } else {
            0
        }
    })
}

/// Exponential gain, log2 discount. Duplicate hits consume rank without gain.
pub fn ndcg_at_k(ids: &[DocId], relevance: &Judgments, k: usize) -> f64 {
    fn dcg(grades: impl Iterator<Item = u8>) -> f64 {
        grades
            .enumerate()
            .map(|(i, g)| (2f64.powi(g.into()) - 1.) / ((i + 2) as f64).log2())
            .sum()
    }
    let mut ideal: Vec<_> = relevance.values().copied().collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let best = dcg(ideal.into_iter().take(k));
    if best == 0. {
        0.
    } else {
        dcg(grades(ids, relevance, k)) / best
    }
}

/// Mean reciprocal rank over equally weighted queries, including misses.
pub fn mrr_at_k(queries: &[(&[DocId], &Judgments)], k: usize) -> f64 {
    queries
        .iter()
        .map(|(ids, rel)| {
            grades(ids, rel, k)
                .position(|g| g > 0)
                .map_or(0., |i| 1. / (i + 1) as f64)
        })
        .sum::<f64>()
        / queries.len().max(1) as f64
}

pub fn recall_at_k(ids: &[DocId], relevance: &Judgments, k: usize) -> f64 {
    let relevant = relevance.values().filter(|&&g| g > 0).count();
    grades(ids, relevance, k).filter(|&g| g > 0).count() as f64 / relevant.max(1) as f64
}

// SplitMix64 with rejection sampling for uniform indices.
struct Rng(u64);
impl Rng {
    fn index(&mut self, n: usize) -> usize {
        let n = n as u64;
        loop {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^= z >> 31;
            if z >= n.wrapping_neg() % n {
                return (z % n) as usize;
            }
        }
    }
}

/// Equal-tail percentile interval for mean candidate minus baseline, resampling
/// query pairs with replacement. Endpoints use empirical inverse CDF ranks.
pub fn paired_bootstrap_ci(
    baseline: &[f64],
    candidate: &[f64],
    samples: usize,
    confidence: f64,
    seed: u64,
) -> Check<(f64, f64)> {
    let n = baseline.len();
    if n == 0 || n != candidate.len() || samples == 0 || !(confidence > 0. && confidence < 1.) {
        return Err("invalid bootstrap dimensions or confidence");
    }
    let deltas: Vec<_> = candidate.iter().zip(baseline).map(|(c, b)| c - b).collect();
    if deltas.iter().any(|d| !d.is_finite()) {
        return Err("nonfinite paired difference");
    }
    let mut rng = Rng(seed);
    let mut means = Vec::new();
    means
        .try_reserve(samples)
        .map_err(|_| "too many bootstrap samples")?;
    for _ in 0..samples {
        let mean = (0..n).map(|_| deltas[rng.index(n)]).sum::<f64>() / n as f64;
        if !mean.is_finite() {
            return Err("bootstrap overflow");
        }
        means.push(mean);
    }
    means.sort_unstable_by(f64::total_cmp);
    let quantile = |p: f64| means[((p * samples as f64).ceil() as usize).saturating_sub(1)];
    Ok((
        quantile((1. - confidence) / 2.),
        quantile((1. + confidence) / 2.),
    ))
}

#[derive(Clone, Copy, Debug)]
pub enum Mutation<'a> {
    Insert(DocId, &'a str, &'a str),
    Update(DocId, &'a str, &'a str),
    Delete(DocId),
    CompactPartial(usize),
    Compact,
}

type Corpus<'a> = BTreeMap<DocId, (&'a str, &'a str)>;

fn compare(index: &Index, corpus: &Corpus<'_>, queries: &[&str], p: Params, k: usize) -> Check<()> {
    let mut clean = Index::default();
    for (&id, &(path, body)) in corpus {
        clean.insert(id, path, body)?;
    }
    if index.df != clean.df
        || index.total_len != clean.total_len
        || index.doc_count() != clean.doc_count()
        || index.avg_doc_len() != clean.avg_doc_len()
    {
        return Err("live corpus statistics differ");
    }
    for (&id, key) in &clean.live {
        let actual = index.live.get(&id).ok_or("missing document")?;
        if actual.0 != id
            || index.docs.get(actual) != clean.docs.get(key)
            || index.dead.contains(actual)
        {
            return Err("wrong live generation");
        }
    }
    // Audit all physical postings, even when queries cannot expose corruption.
    let mut terms = Postings::new();
    let mut trigrams = Postings::new();
    for (&key, doc) in &index.docs {
        if index.live.get(&key.0) != Some(&key) && !index.dead.contains(&key) {
            return Err("untracked generation");
        }
        for term in doc.tf.keys() {
            terms.entry(term.clone()).or_default().insert(key);
        }
        for tri in grams(&doc.folded) {
            trigrams.entry(tri).or_default().insert(key);
        }
    }
    if index.docs.len() != corpus.len() + index.dead.len()
        || terms != index.terms
        || trigrams != index.trigrams
    {
        return Err("orphaned or missing postings");
    }
    for &q in queries {
        if !q.is_empty() {
            let folded = q.to_lowercase();
            let expected = corpus
                .iter()
                .filter_map(|(&id, (_, body))| {
                    let count = body.to_lowercase().matches(&folded).count();
                    (count > 0).then_some((id, count as f64))
                })
                .collect();
            if index.literal(&folded) != ranked(expected) {
                return Err("literal rank differs from exhaustive scan");
            }
        }
        if index.bm25(q, p)? != clean.bm25(q, p)?
            || index.search(q, p, k)? != clean.search(q, p, k)?
        {
            return Err("ranking or score mismatch");
        }
    }
    Ok(())
}

/// Check each requested collection on both sides, then always check a final
/// full collection. Invalid lifecycle operations return an error.
pub fn verify_equivalence_against_clean_rebuild(
    trace: &[Mutation<'_>],
    queries: &[&str],
    p: Params,
    k: usize,
) -> Check<()> {
    p.validate()?;
    let mut index = Index::default();
    let mut corpus = Corpus::new();
    let mut dead = 0usize;
    for op in trace.iter().copied().chain([Mutation::Compact]) {
        match op {
            Mutation::Insert(id, path, body) => {
                if corpus.insert(id, (path, body)).is_some() {
                    return Err("insert of live ID");
                }
                index.insert(id, path, body)?;
            }
            Mutation::Update(id, path, body) => {
                if corpus.insert(id, (path, body)).is_none() {
                    return Err("update of absent ID");
                }
                index.update(id, path, body)?;
                dead += 1;
            }
            Mutation::Delete(id) => {
                corpus.remove(&id).ok_or("delete of absent ID")?;
                index.delete(id)?;
                dead += 1;
            }
            Mutation::CompactPartial(_) | Mutation::Compact => {
                compare(&index, &corpus, queries, p, k)?;
                if let Mutation::CompactPartial(limit) = op {
                    index.compact_partial(limit);
                    dead = dead.saturating_sub(limit);
                } else {
                    index.compact();
                    dead = 0;
                }
                compare(&index, &corpus, queries, p, k)?;
            }
        }
        if index.tombstones() != dead || index.docs.len() != corpus.len() + dead {
            return Err("incorrect tombstone overhead");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mutation::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    #[test]
    fn unicode_and_bm25() {
        assert_eq!(
            tokenize("HTTPServer_δοκιμήΚώδικα/naïveÜber 東京🦀fooBar"),
            [
                "http",
                "server",
                "δοκιμή",
                "κώδικα",
                "naïve",
                "über",
                "東京",
                "foo",
                "bar"
            ]
        );
        let mut idx = Index::default();
        let p = Params::default();
        assert_eq!(idx.avg_doc_len(), 0.);
        assert!(idx.search("a", p, 3).unwrap().is_empty());
        idx.insert(9, "", "東京").unwrap();
        close(idx.bm25("東京", p).unwrap()[0].score, (4f64 / 3.).ln());
        close(idx.search("東京", p, 1).unwrap()[0].score, 2. / 61.);
        idx.insert(2, "", "東京 東京 hello").unwrap();
        assert_eq!(idx.df("東京"), 2);
        assert_eq!(idx.avg_doc_len(), 2.);
        let p = Params {
            k1: 2.,
            b: 0.5,
            ..p
        };
        let hits = idx.bm25("東京", p).unwrap();
        assert_eq!(hits[0].doc_id, 2);
        close(hits[0].score, 1.2f64.ln() * 6. / 4.5);
        close(hits[1].score, 1.2f64.ln() * 3. / 2.5);
        close(idx.bm25("hello", p).unwrap()[0].score, 2f64.ln() * 3. / 3.5);
    }

    #[test]
    fn fusion_and_channel_order() {
        let p = Params {
            k_rrf: 1.,
            weights: [1., 1., 2.],
            ..Params::default()
        };
        let hits = rrf([&[9, 2], &[2, 9], &[7]], p).unwrap();
        assert_eq!(hits.iter().map(|h| h.doc_id).collect::<Vec<_>>(), [7, 2, 9]);
        close(hits[0].score, 1.);
        close(hits[1].score, 0.5 + 1. / 3.);
        let mut idx = Index::default();
        idx.insert(2, "abcd/lib.rs", "abc bcd").unwrap();
        idx.insert(9, "src/abcd.rs", "abcd abcd").unwrap();
        idx.insert(3, "src/lib.rs", "ABCD").unwrap();
        let literal = Params {
            weights: [0., 1., 0.],
            ..p
        };
        let hits = idx.search("abcd", literal, 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, 9);
        let path = Params {
            weights: [0., 0., 1.],
            ..p
        };
        assert_eq!(idx.search("abcd", path, 1).unwrap()[0].doc_id, 9);
        assert_eq!(idx.search("abcd", p, 1).unwrap().len(), 1);
        assert!(idx.search("", p, 1).unwrap().is_empty());
        assert!(idx.search("a", p, 0).unwrap().is_empty());
        idx.insert(1, "src/lib.rs", "ABCD").unwrap();
        assert_eq!(idx.search("abcd", literal, 3).unwrap()[1].doc_id, 1);
        assert_eq!(idx.bm25("abcd", p).unwrap()[1].doc_id, 1);
    }

    #[test]
    fn quality() {
        let rel = Judgments::from([(1, 3), (2, 1), (3, 0)]);
        let ids = [3, 2, 1];
        let discount = 1. / 3f64.log2();
        close(ndcg_at_k(&ids, &rel, 3), (discount + 3.5) / (7. + discount));
        close(ndcg_at_k(&[2, 2], &rel, 2), 1. / (7. + discount));
        close(recall_at_k(&[2, 2], &rel, 2), 0.5);
        close(
            mrr_at_k(&[(&ids, &rel), (&[3, 1], &rel), (&[3], &rel)], 2),
            1. / 3.,
        );
        assert_eq!(ndcg_at_k(&ids, &rel, 0), 0.);
        assert_eq!(recall_at_k(&ids, &Judgments::new(), 1), 0.);
        assert_eq!(mrr_at_k(&[], 2), 0.);
        assert_eq!(
            paired_bootstrap_ci(&[1., 4.], &[0., 3.], 100, 0.95, 7),
            Ok((-1., -1.))
        );
        let sample = || paired_bootstrap_ci(&[0., 0.], &[1., -1.], 500, 0.95, 0);
        assert_eq!(sample(), sample());
        assert_eq!(sample(), Ok((-1., 1.)));
    }

    #[test]
    fn rejects_invalid_input_even_without_hits() {
        let p = Params::default();
        for x in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.] {
            for bad in [
                Params {
                    weights: [0., x, 1.],
                    ..p
                },
                Params { k_rrf: x, ..p },
                Params { k1: x, ..p },
                Params { b: x, ..p },
            ] {
                assert!(Index::default().search("", bad, 0).is_err());
            }
        }
        assert!(Params { k_rrf: 0., ..p }.validate().is_err());
        assert!(Params { b: 1.1, ..p }.validate().is_err());
        assert!(rrf([&[4, 4], &[], &[]], p).is_err());
        assert!(paired_bootstrap_ci(&[], &[], 1, 0.9, 1).is_err());
        assert!(paired_bootstrap_ci(&[1.], &[], 1, 0.9, 1).is_err());
        assert!(paired_bootstrap_ci(&[1.], &[f64::NAN], 1, 0.9, 1).is_err());
        assert!(paired_bootstrap_ci(&[1.], &[1.], 0, 0.9, 1).is_err());
        assert!(paired_bootstrap_ci(&[1.], &[1.], 1, 1., 1).is_err());
        assert!(verify_equivalence_against_clean_rebuild(&[Delete(4)], &[], p, 1).is_err());
    }

    #[test]
    fn no_zombies_after_reuse() {
        let mut idx = Index::default();
        idx.insert(1, "old", "stale").unwrap();
        idx.update(1, "temp", "obsolete").unwrap();
        idx.delete(1).unwrap();
        idx.insert(1, "", "new").unwrap();
        for remaining in (0..=2).rev() {
            assert_eq!(idx.tombstones(), remaining);
            assert_eq!(idx.df("stale"), 0);
            for query in ["old", "temp", "stale", "obsolete"] {
                assert!(idx.search(query, Params::default(), 10).unwrap().is_empty());
            }
            idx.compact_partial(1);
        }
        idx.delete(1).unwrap();
        idx.compact();
        assert!(idx.docs.is_empty() && idx.terms.is_empty() && idx.trigrams.is_empty());
    }

    #[test]
    fn randomized_lifecycles() {
        let bodies = [
            "",
            "fooBar foo",
            "FOO_bar",
            "東京Δelta",
            "abc bcd",
            "abcd",
            "x",
            "🦀",
        ];
        let paths = ["foo.rs", "src/foo/bar.rs", "東京/x", ""];
        let queries = ["foo", "bar", "東京", "abcd", "x", "🦀", "absent"];
        for seed in 0..512 {
            let mut rng = Rng(seed);
            let mut trace = vec![
                Insert(0, "", "old"),
                Update(0, "", "foo"),
                Update(0, "", "bar"),
                CompactPartial(1),
                Delete(0),
                Insert(0, "", "x"),
            ];
            let mut live = [false; 8];
            live[0] = true;
            for step in 0..32 {
                let slot = rng.index(live.len());
                let id = slot as u64;
                let path = paths[rng.index(paths.len())];
                let body = bodies[rng.index(bodies.len())];
                trace.push(match rng.index(16) {
                    0 => Compact,
                    1 => CompactPartial(rng.index(5)),
                    _ if !live[slot] => {
                        live[slot] = true;
                        Insert(id, path, body)
                    }
                    2..=6 => {
                        live[slot] = false;
                        Delete(id)
                    }
                    _ => Update(id, path, body),
                });
                if step == 15 {
                    trace.push(Compact);
                }
            }
            let p = Params {
                b: rng.index(11) as f64 / 10.,
                k1: rng.index(21) as f64 / 10.,
                ..Params::default()
            };
            verify_equivalence_against_clean_rebuild(&trace, &queries, p, 1 + rng.index(10))
                .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        }
    }
}
