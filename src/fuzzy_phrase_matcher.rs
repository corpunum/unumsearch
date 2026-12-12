// SPDX-License-Identifier: Apache-2.0
//! Scalar-based fuzzy vocabulary expansion and minimal positional covers.
//! Token APIs preserve spelling exactly. Text APIs use the shared code tokenizer.

pub use crate::fuzzy_automaton_verify::{
    banded_ukkonen as levenshtein_distance_bounded, optimal_string_alignment as osa_distance,
    wagner_fischer as levenshtein_distance,
};
use crate::hybrid_rank_verify::tokenize;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Metric {
    #[default]
    Levenshtein,
    Osa,
}

#[derive(Clone, Debug, Default)]
struct Band {
    first: usize,
    costs: Vec<usize>,
}

impl Band {
    fn get(&self, column: usize) -> usize {
        self.costs
            .get(column.wrapping_sub(self.first))
            .copied()
            .unwrap_or(usize::MAX)
    }
}

/// A live prefix state. Clones share the pattern and can follow separate branches.
#[derive(Clone, Debug)]
pub struct FuzzyAutomaton {
    pattern: Arc<[char]>,
    metric: Metric,
    k: usize,
    depth: usize,
    last: Option<char>,
    row: Band,
    older: Band,
}

impl FuzzyAutomaton {
    pub fn new(pattern: &str, max_edits: usize, metric: Metric) -> Self {
        let pattern: Arc<[char]> = pattern.chars().collect();
        let costs = (0..=pattern.len().min(max_edits)).collect();
        Self {
            pattern,
            metric,
            k: max_edits,
            depth: 0,
            last: None,
            row: Band { first: 0, costs },
            older: Band::default(),
        }
    }

    /// Distance if the input ends here and is within budget.
    pub fn distance(&self) -> Option<usize> {
        let d = self.row.get(self.pattern.len());
        (d <= self.k).then_some(d)
    }

    /// Returns None when no continuation can match. Even an OSA swap
    /// skipping this row costs as much as deleting its first input scalar,
    /// so a successful swap would imply a live cell in the skipped row.
    pub fn step(&self, ch: char) -> Option<Self> {
        let depth = self.depth + 1;
        let first = depth.saturating_sub(self.k);
        let end = depth.saturating_add(self.k).min(self.pattern.len());
        if first > end {
            return None;
        }
        let mut costs = Vec::with_capacity(end - first + 1);
        let mut left = usize::MAX;
        let mut best = usize::MAX;
        for j in first..=end {
            let mut d = left.min(self.row.get(j)).saturating_add(1);
            if j > 0 {
                d = d.min(
                    self.row
                        .get(j - 1)
                        .saturating_add(usize::from(ch != self.pattern[j - 1])),
                );
            }
            if self.metric == Metric::Osa
                && j >= 2
                && self.last == Some(self.pattern[j - 1])
                && ch == self.pattern[j - 2]
            {
                d = d.min(self.older.get(j - 2).saturating_add(1));
            }
            best = best.min(d);
            costs.push(d);
            left = d;
        }
        if best > self.k {
            return None;
        }
        Some(Self {
            pattern: self.pattern.clone(),
            metric: self.metric,
            k: self.k,
            depth,
            last: Some(ch),
            row: Band { first, costs },
            older: if self.metric == Metric::Osa {
                self.row.clone()
            } else {
                Band::default()
            },
        })
    }
}

/// Restricted Damerau–Levenshtein with a symmetric diagonal band.
pub fn osa_distance_bounded(a: &str, b: &str, max_edits: usize) -> Option<usize> {
    let (m, n) = (a.chars().count(), b.chars().count());
    if m.abs_diff(n) > max_edits {
        return None;
    }
    let (pattern, input) = if m <= n { (a, b) } else { (b, a) };
    input
        .chars()
        .try_fold(
            FuzzyAutomaton::new(pattern, max_edits, Metric::Osa),
            |state, ch| state.step(ch),
        )?
        .distance()
}

#[derive(Default, Debug)]
struct Node {
    children: BTreeMap<char, usize>,
    terminal: Option<(String, usize)>,
}

/// Arena-backed vocabulary. Results follow lexicographic term order.
#[derive(Debug)]
pub struct PrefixTrie {
    nodes: Vec<Node>,
}

impl Default for PrefixTrie {
    fn default() -> Self {
        Self {
            nodes: vec![Node::default()],
        }
    }
}

impl PrefixTrie {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the ID for an existing term, returning its previous ID.
    pub fn insert(&mut self, term: &str, term_id: usize) -> Option<usize> {
        let mut at = 0;
        for ch in term.chars() {
            at = if let Some(&next) = self.nodes[at].children.get(&ch) {
                next
            } else {
                let next = self.nodes.len();
                self.nodes.push(Node::default());
                self.nodes[at].children.insert(ch, next);
                next
            };
        }
        self.nodes[at]
            .terminal
            .replace((term.to_owned(), term_id))
            .map(|(_, id)| id)
    }

    fn find(&self, prefix: &str) -> Option<usize> {
        prefix
            .chars()
            .try_fold(0, |at, ch| self.nodes[at].children.get(&ch).copied())
    }

    pub fn prefix_candidates(&self, prefix: &str) -> Vec<(&str, usize)> {
        let mut stack: Vec<_> = self.find(prefix).into_iter().collect();
        let mut out = Vec::new();
        while let Some(at) = stack.pop() {
            let node = &self.nodes[at];
            if let Some((term, id)) = &node.terminal {
                out.push((term.as_str(), *id));
            }
            stack.extend(node.children.values().rev());
        }
        out
    }

    /// Returns (term, distance, term ID) for whole-term matches.
    pub fn fuzzy_search(&self, query: &str, k: usize, metric: Metric) -> Vec<(&str, usize, usize)> {
        let mut stack = vec![(0, FuzzyAutomaton::new(query, k, metric))];
        let mut out = Vec::new();
        while let Some((at, state)) = stack.pop() {
            let node = &self.nodes[at];
            if let Some((term, id)) = &node.terminal {
                if let Some(d) = state.distance() {
                    out.push((term.as_str(), d, *id));
                }
            }
            for (&ch, &child) in node.children.iter().rev() {
                if let Some(next) = state.step(ch) {
                    stack.push((child, next));
                }
            }
        }
        out
    }

    pub fn fuzzy_search_levenshtein(&self, query: &str, k: usize) -> Vec<(&str, usize, usize)> {
        self.fuzzy_search(query, k, Metric::Levenshtein)
    }
    pub fn fuzzy_search_osa(&self, query: &str, k: usize) -> Vec<(&str, usize, usize)> {
        self.fuzzy_search(query, k, Metric::Osa)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Cover {
    pub start: usize,
    pub end: usize,
}

impl Cover {
    pub fn span_len(self) -> usize {
        self.end - self.start + 1
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CoverDensity {
    pub score: f64,
    pub min_span: Option<usize>,
    pub cover_count: usize,
    pub covers: Vec<Cover>,
}

pub const DEFAULT_K_PARAM: f64 = 16.0;

#[derive(Clone, Copy)]
struct Witness {
    start: usize,
    edits: usize,
}

// Merge postings by position, visiting later query slots first on ties.
// A completed window is minimal iff its start advances beyond the last
// emitted start. Each occurrence costs O(log m) for m query slots.
fn sweep<I: Iterator<Item = (usize, usize)>>(
    mut lists: Vec<I>,
    ordered: bool,
    mut emit: impl FnMut(Cover, usize),
) {
    let m = lists.len();
    let mut heap = BinaryHeap::new();
    for (slot, list) in lists.iter_mut().enumerate() {
        let Some((pos, d)) = list.next() else { return };
        heap.push((Reverse(pos), slot, d));
    }
    let mut latest: Vec<Option<Witness>> = vec![None; m];
    let mut positions = BTreeSet::new();
    let mut total = 0;
    let mut previous = None;
    while let Some(&(Reverse(end), _, _)) = heap.peek() {
        while heap.peek().is_some_and(|&(Reverse(pos), _, _)| pos == end) {
            let (_, slot, d) = heap.pop().unwrap();
            if let Some((pos, cost)) = lists[slot].next() {
                heap.push((Reverse(pos), slot, cost));
            }
            if ordered {
                // Latest feasible start for the prefix through this slot.
                // Descending slot order prevents reusing the current position.
                let candidate = if slot == 0 {
                    Witness {
                        start: end,
                        edits: d,
                    }
                } else if let Some(prefix) = latest[slot - 1] {
                    Witness {
                        start: prefix.start,
                        edits: prefix.edits + d,
                    }
                } else {
                    continue;
                };
                if latest[slot].is_none_or(|old| {
                    candidate.start > old.start
                        || (candidate.start == old.start && candidate.edits < old.edits)
                }) {
                    latest[slot] = Some(candidate);
                }
            } else {
                if let Some(old) = latest[slot] {
                    positions.remove(&(old.start, slot));
                    total -= old.edits;
                }
                latest[slot] = Some(Witness {
                    start: end,
                    edits: d,
                });
                positions.insert((end, slot));
                total += d;
            }
        }
        let witness = if ordered {
            latest[m - 1]
        } else if positions.len() == m {
            Some(Witness {
                start: positions.first().unwrap().0,
                edits: total,
            })
        } else {
            None
        };
        if let Some(Witness { start, edits }) = witness {
            if previous.is_none_or(|p| start > p) {
                emit(Cover { start, end }, edits);
                previous = Some(start);
            }
        }
    }
}

/// Input lists must be sorted ascending. Unordered slots may share a position.
pub fn minimal_covers(postings: &[Vec<usize>], ordered: bool) -> Vec<Cover> {
    let mut covers = Vec::new();
    sweep(
        postings
            .iter()
            .map(|list| list.iter().map(|&pos| (pos, 0)))
            .collect(),
        ordered,
        |c, _| covers.push(c),
    );
    covers
}

pub fn unordered_minimal_covers(postings: &[Vec<usize>]) -> Vec<Cover> {
    minimal_covers(postings, false)
}
pub fn ordered_minimal_covers(postings: &[Vec<usize>]) -> Vec<Cover> {
    minimal_covers(postings, true)
}

fn contribution(c: Cover, k_param: f64) -> f64 {
    (k_param / c.span_len() as f64).min(1.0)
}

/// Clarke–Cormack–Tudhope density for inclusive spans. Panics for
/// nonpositive or nonfinite smoothing parameters.
pub fn cover_density(covers: Vec<Cover>, k_param: f64) -> CoverDensity {
    assert!(k_param.is_finite() && k_param > 0.0);
    CoverDensity {
        score: covers.iter().map(|&c| contribution(c, k_param)).sum(),
        min_span: covers.iter().map(|c| c.span_len()).min(),
        cover_count: covers.len(),
        covers,
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct PhraseQuery {
    pub max_edits: usize,
    pub metric: Metric,
    pub ordered: bool,
    pub k_param: f64,
}

impl Default for PhraseQuery {
    fn default() -> Self {
        Self {
            max_edits: 0,
            metric: Metric::Levenshtein,
            ordered: true,
            k_param: DEFAULT_K_PARAM,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhraseMatch {
    pub doc_id: u64,
    /// Sum of cover contributions divided individually by 1 + witness edits.
    pub score: f64,
    /// Unpenalized density and zero-based inclusive token spans.
    pub density: CoverDensity,
}

#[derive(Debug, Default)]
pub struct FuzzyPhraseMatcher {
    vocabulary: PrefixTrie,
    postings: Vec<BTreeMap<u64, Vec<usize>>>,
    documents: BTreeSet<u64>,
}

impl FuzzyPhraseMatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Duplicate document IDs return false and leave the index unchanged.
    pub fn add_document(&mut self, doc_id: u64, text: &str) -> bool {
        self.add_tokens(doc_id, &tokenize(text))
    }

    pub fn add_tokens(&mut self, doc_id: u64, tokens: &[impl AsRef<str>]) -> bool {
        if !self.documents.insert(doc_id) {
            return false;
        }
        for (pos, token) in tokens.iter().enumerate() {
            let term = token.as_ref();
            let id = self
                .vocabulary
                .find(term)
                .and_then(|at| self.vocabulary.nodes[at].terminal.as_ref().map(|t| t.1))
                .unwrap_or_else(|| {
                    let id = self.postings.len();
                    self.vocabulary.insert(term, id);
                    self.postings.push(BTreeMap::new());
                    id
                });
            self.postings[id].entry(doc_id).or_default().push(pos);
        }
        true
    }

    pub fn search(&self, query: &str, options: PhraseQuery) -> Vec<PhraseMatch> {
        self.search_tokens(&tokenize(query), options)
    }

    /// Each slot merges disjoint variant postings. Unordered covers use
    /// the latest occurrence per slot. Ordered prefixes keep the cheapest
    /// witness among those with the latest start. Panics for invalid k_param.
    pub fn search_tokens(
        &self,
        terms: &[impl AsRef<str>],
        options: PhraseQuery,
    ) -> Vec<PhraseMatch> {
        let PhraseQuery {
            max_edits,
            metric,
            ordered,
            k_param,
        } = options;
        assert!(k_param.is_finite() && k_param > 0.0);
        let mut candidates: BTreeMap<u64, Vec<Vec<(usize, usize)>>> = BTreeMap::new();
        for (slot, term) in terms.iter().enumerate() {
            for (_, d, id) in self
                .vocabulary
                .fuzzy_search(term.as_ref(), max_edits, metric)
            {
                for (&doc, positions) in &self.postings[id] {
                    let lists = if slot == 0 {
                        candidates.entry(doc).or_default()
                    } else if let Some(lists) = candidates.get_mut(&doc) {
                        lists
                    } else {
                        continue;
                    };
                    if lists.len() == slot {
                        lists.push(Vec::new());
                    }
                    lists[slot].extend(positions.iter().map(|&p| (p, d)));
                }
            }
            candidates.retain(|_, lists| lists.len() > slot);
            if candidates.is_empty() {
                return Vec::new();
            }
        }
        let mut hits = Vec::new();
        for (doc_id, mut lists) in candidates {
            for list in &mut lists {
                list.sort_unstable();
            }
            let mut covers = Vec::new();
            let mut score = 0.0;
            sweep(
                lists.into_iter().map(Vec::into_iter).collect(),
                ordered,
                |c, d| {
                    covers.push(c);
                    score += contribution(c, k_param) / (1.0 + d as f64);
                },
            );
            if !covers.is_empty() {
                hits.push(PhraseMatch {
                    doc_id,
                    score,
                    density: cover_density(covers, k_param),
                });
            }
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.doc_id.cmp(&b.doc_id)));
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzzy_automaton_verify::damerau_levenshtein;

    fn words(depth: usize) -> Vec<String> {
        let mut words = vec![String::new()];
        for _ in 0..depth {
            words = words
                .into_iter()
                .flat_map(|w| [format!("{w}a"), format!("{w}界"), format!("{w}🙂")])
                .chain([String::new()])
                .collect();
        }
        words.sort();
        words
    }

    #[test]
    fn levenshtein_axioms() {
        let grid = words(2);
        for a in &grid {
            for b in &grid {
                let d = levenshtein_distance(a, b);
                assert_eq!(d == 0, a == b);
                assert_eq!(d, levenshtein_distance(b, a));
                for c in &grid {
                    assert!(d <= levenshtein_distance(a, c) + levenshtein_distance(c, b));
                }
            }
        }
    }

    #[test]
    fn adjacent_swaps() {
        for (a, b) in [("ab", "ba"), ("algorithm", "algortihm"), ("λ🙂", "🙂λ")] {
            assert_eq!(osa_distance(a, b), 1);
            assert_eq!(levenshtein_distance(a, b), 2);
            assert_eq!(osa_distance_bounded(a, b, 1), Some(1));
        }
    }

    #[test]
    fn restricted_edits() {
        assert_eq!(damerau_levenshtein("ca", "abc"), 2);
        assert_eq!(osa_distance("ca", "abc"), 3);
        assert_eq!(osa_distance_bounded("ca", "abc", 2), None);
    }

    #[test]
    fn bounded_grid() {
        let grid = words(4);
        for a in &grid {
            for b in &grid {
                let lev = levenshtein_distance(a, b);
                let osa = osa_distance(a, b);
                for k in 0..=3 {
                    assert_eq!(
                        levenshtein_distance_bounded(a, b, k),
                        (lev <= k).then_some(lev)
                    );
                    assert_eq!(
                        osa_distance_bounded(a, b, k),
                        (osa <= k).then_some(osa),
                        "{a} {b} {k}"
                    );
                }
            }
        }
    }

    #[test]
    fn extreme_budgets() {
        for bounded in [osa_distance_bounded, levenshtein_distance_bounded] {
            assert_eq!(bounded("", "", 0), Some(0));
            assert_eq!(bounded("🙂", "", 0), None);
            assert_eq!(bounded("", "α🙂", usize::MAX), Some(2));
            assert_eq!(bounded("abc", "xyz", usize::MAX), Some(3));
        }
    }

    #[test]
    fn streaming_branches_and_pruning() {
        let root = FuzzyAutomaton::new("ab", 1, Metric::Osa);
        assert_eq!(root.distance(), None);
        let b = root.step('b').unwrap();
        assert_eq!(b.step('a').unwrap().distance(), Some(1));
        assert_eq!(
            root.step('a').unwrap().step('b').unwrap().distance(),
            Some(0)
        );
        assert!(root.step('x').unwrap().step('y').is_none());
    }

    #[test]
    fn empty_pattern() {
        let state = FuzzyAutomaton::new("", 1, Metric::Levenshtein);
        assert_eq!(state.distance(), Some(0));
        let next = state.step('界').unwrap();
        assert_eq!(next.distance(), Some(1));
        assert!(next.step('界').is_none());
    }

    #[test]
    fn prefix_order_and_replacement() {
        let mut trie = PrefixTrie::new();
        assert!(trie.prefix_candidates("").is_empty());
        for (id, term) in ["猫🙂", "猫", "", "猫α", "a"].iter().enumerate() {
            trie.insert(term, id);
        }
        assert_eq!(trie.insert("猫", 9), Some(1));
        assert_eq!(
            trie.prefix_candidates("猫"),
            [("猫", 9), ("猫α", 3), ("猫🙂", 0)]
        );
        assert_eq!(trie.prefix_candidates("").len(), 5);
        assert!(trie.prefix_candidates("犬").is_empty());
    }

    fn compare_trie(metric: Metric) {
        let grid = words(3);
        let mut trie = PrefixTrie::new();
        for (id, term) in grid.iter().enumerate().rev() {
            trie.insert(term, id);
        }
        for q in &grid {
            for k in 0..=3 {
                let (actual, full): (_, fn(&str, &str) -> usize) = match metric {
                    Metric::Osa => (trie.fuzzy_search_osa(q, k), osa_distance),
                    Metric::Levenshtein => {
                        (trie.fuzzy_search_levenshtein(q, k), levenshtein_distance)
                    }
                };
                let expected: Vec<_> = grid
                    .iter()
                    .enumerate()
                    .filter_map(|(id, t)| {
                        let d = full(q, t);
                        (d <= k).then_some((t.as_str(), d, id))
                    })
                    .collect();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn trie_osa() {
        compare_trie(Metric::Osa)
    }
    #[test]
    fn trie_levenshtein() {
        compare_trie(Metric::Levenshtein)
    }

    fn span(start: usize, end: usize) -> Cover {
        Cover { start, end }
    }

    #[test]
    fn reverse_order() {
        let postings = [vec![6], vec![2]];
        assert_eq!(unordered_minimal_covers(&postings), [span(2, 6)]);
        assert!(ordered_minimal_covers(&postings).is_empty());
    }

    #[test]
    fn exclude_enclosing_spans() {
        let postings = [vec![1, 3, 7], vec![4, 5, 8]];
        assert_eq!(ordered_minimal_covers(&postings), [span(3, 4), span(7, 8)]);
        assert_eq!(
            unordered_minimal_covers(&postings),
            [span(3, 4), span(5, 7), span(7, 8)]
        );
    }

    #[test]
    fn strict_order_on_ties() {
        let postings = [vec![1, 1, 3, 4], vec![1, 3, 4]];
        assert_eq!(ordered_minimal_covers(&postings), [span(1, 3), span(3, 4)]);
        assert_eq!(
            unordered_minimal_covers(&postings),
            [span(1, 1), span(3, 3), span(4, 4)]
        );
    }

    #[test]
    fn exhaustive_three_slot_covers() {
        let sets: Vec<Vec<usize>> = (0..16)
            .map(|mask| (0..4).filter(|i| mask & (1 << i) != 0).collect())
            .collect();
        for a in &sets {
            for b in &sets {
                for c in &sets {
                    let lists = [a.clone(), b.clone(), c.clone()];
                    for ordered in [false, true] {
                        let valid = |lo, hi| {
                            a.iter().any(|&x| {
                                b.iter().any(|&y| {
                                    c.iter().any(|&z| {
                                        lo <= x.min(y).min(z)
                                            && x.max(y).max(z) <= hi
                                            && (!ordered || (x < y && y < z))
                                    })
                                })
                            })
                        };
                        let mut expected = Vec::new();
                        for lo in 0..4 {
                            for hi in lo..4 {
                                if valid(lo, hi)
                                    && (lo == hi || (!valid(lo + 1, hi) && !valid(lo, hi - 1)))
                                {
                                    expected.push(span(lo, hi));
                                }
                            }
                        }
                        assert_eq!(
                            minimal_covers(&lists, ordered),
                            expected,
                            "{lists:?} ordered={ordered}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn missing_postings() {
        assert!(ordered_minimal_covers(&[]).is_empty());
        assert!(unordered_minimal_covers(&[vec![1], vec![]]).is_empty());
        let d = cover_density(vec![], 16.0);
        assert_eq!((d.min_span, d.cover_count, d.score), (None, 0, 0.0));
    }

    #[test]
    fn single_term_density() {
        let d = cover_density(ordered_minimal_covers(&[vec![2, 2, 7]]), 0.5);
        assert_eq!(d.covers, [span(2, 2), span(7, 7)]);
        assert_eq!((d.score, d.cover_count, d.min_span), (1.0, 2, Some(1)));
    }

    #[test]
    fn density_formula_and_additivity() {
        let first = cover_density(vec![span(0, 7)], 2.0);
        let both = cover_density(vec![span(0, 7), span(10, 11)], 2.0);
        assert!(both.score > first.score);
        assert_eq!((both.score, both.min_span), (1.25, Some(2)));
    }

    #[test]
    fn tighter_never_worse() {
        let mut last = 1.0;
        for end in 0..100 {
            let d = cover_density(vec![span(0, end)], DEFAULT_K_PARAM);
            assert!(d.score <= last);
            last = d.score;
        }
    }

    #[test]
    #[should_panic]
    fn invalid_smoothing() {
        cover_density(vec![], 0.0);
    }

    #[test]
    fn multilingual_tokens() {
        let mut index = FuzzyPhraseMatcher::new();
        index.add_tokens(1, &["Ελλάδα", "мир", "東京", "café", "🙂"]);
        let hits = index.search_tokens(
            &["Ελλάδα", "мир", "東京", "cafe", "🙂"],
            PhraseQuery {
                max_edits: 1,
                ..Default::default()
            },
        );
        assert_eq!(hits[0].density.covers, [span(0, 4)]);
        assert_eq!(hits[0].score, 0.5);
    }

    #[test]
    fn metric_changes_results() {
        let mut index = FuzzyPhraseMatcher::new();
        index.add_document(1, "fast algortihm");
        let mut q = PhraseQuery {
            max_edits: 1,
            ..Default::default()
        };
        assert!(index.search("fast algorithm", q).is_empty());
        q.metric = Metric::Osa;
        assert_eq!(index.search("fast algorithm", q)[0].score, 0.5);
    }

    #[test]
    fn merged_variants_and_ties() {
        let mut index = FuzzyPhraseMatcher::new();
        for id in [42, 3] {
            index.add_document(id, "red fox");
        }
        index.add_document(7, "red fox red fix");
        index.add_document(1, "red fix");
        let q = PhraseQuery {
            max_edits: 1,
            ..Default::default()
        };
        let hits = index.search("red fox", q);
        assert_eq!(
            hits.iter().map(|h| (h.doc_id, h.score)).collect::<Vec<_>>(),
            [(7, 1.5), (3, 1.0), (42, 1.0), (1, 0.5)]
        );
        assert_eq!(hits[0].density.score, 2.0);
        assert_eq!(
            serde_json::to_value(&hits).unwrap()[0]["density"]["cover_count"],
            2
        );
        assert_eq!(index.search("red fox", q), hits);
    }

    #[test]
    fn order_and_slack() {
        let mut index = FuzzyPhraseMatcher::new();
        index.add_document(5, "fox the quick red");
        assert!(index.search("red fox", PhraseQuery::default()).is_empty());
        let q = PhraseQuery {
            ordered: false,
            k_param: 1.0,
            ..Default::default()
        };
        assert_eq!(index.search("red fox", q)[0].score, 0.25);
    }

    #[test]
    fn document_intersection_and_duplicate_id() {
        let mut index = FuzzyPhraseMatcher::new();
        assert!(index.add_document(1, "red"));
        assert!(!index.add_document(1, "fox"));
        index.add_document(2, "fox");
        for query in ["", "red fox", "red red", "fox blue"] {
            assert!(index.search(query, PhraseQuery::default()).is_empty());
        }
        assert_eq!(index.search("fox", PhraseQuery::default())[0].doc_id, 2);
    }
}
