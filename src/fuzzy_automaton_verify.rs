// SPDX-License-Identifier: Apache-2.0
//! In-memory fuzzy symbol search and reference distances. Each Unicode scalar
//! costs one edit. No normalization, case folding or grapheme segmentation.
//!
//! Levenshtein and unrestricted Damerau–Levenshtein are shortest-path
//! distances on strings. Edits cost one, so only identical strings have
//! distance zero. Reversing edits preserves cost (symmetry), and joining
//! two edit scripts gives an upper bound on the shortest script (triangle
//! inequality). OSA restricts which scripts can be joined.

use std::collections::{BTreeMap, HashMap};

fn shorter_first<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    }
}

/// Exact Levenshtein distance using one row of length min(m,n) + 1.
pub fn wagner_fischer(a: &str, b: &str) -> usize {
    let (a, b) = shorter_first(a, b);
    let cols: Vec<_> = a.chars().collect();
    let mut row: Vec<_> = (0..=cols.len()).collect();
    for (i, y) in b.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &x) in cols.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(x != y)).min(1 + above.min(row[j]));
            diagonal = above;
        }
    }
    row[cols.len()]
}

/// Exact Levenshtein distance if at most k, otherwise None. A path costing
/// at most k stays within k diagonals and crosses every row at cost <= k.
pub fn banded_ukkonen(a: &str, b: &str, k: usize) -> Option<usize> {
    let (a, b) = shorter_first(a, b);
    let (m, n) = (a.chars().count(), b.chars().count());
    if n - m > k {
        return None;
    }
    let k = k.min(n);
    let inf = k + 1;
    let cols: Vec<_> = a.chars().collect();
    let mut row: Vec<_> = (0..=m).map(|j| j.min(inf)).collect();
    for (i, y) in (1usize..).zip(b.chars()) {
        let lo = i.saturating_sub(k).max(1);
        let hi = (i + k).min(m);
        let mut diagonal = row[lo - 1];
        // Invalidate the column that just left the band. Columns beyond
        // the right edge still contain their initial sentinel.
        row[lo - 1] = if lo == 1 { i.min(inf) } else { inf };
        let mut best = row[lo - 1];
        for j in lo..=hi {
            let above = row[j];
            row[j] = (diagonal + usize::from(cols[j - 1] != y)).min(1 + above.min(row[j - 1]));
            diagonal = above;
            best = best.min(row[j]);
        }
        if best > k {
            return None;
        }
    }
    (row[m] <= k).then_some(row[m])
}

/// Restricted Damerau distance. OSA forbids editing a substring twice,
/// so it can violate the triangle inequality and is unsuitable for BK pruning.
pub fn optimal_string_alignment(a: &str, b: &str) -> usize {
    let (a, b) = shorter_first(a, b);
    let cols: Vec<_> = a.chars().collect();
    let mut prev: Vec<_> = (0..=cols.len()).collect();
    let mut older = prev.clone();
    let mut row = prev.clone();
    let mut last = None;
    for (i, y) in b.chars().enumerate() {
        row[0] = i + 1;
        for (j, &x) in cols.iter().enumerate() {
            row[j + 1] = (prev[j] + usize::from(x != y)).min(1 + prev[j + 1].min(row[j]));
            if j > 0 && last == Some(x) && cols[j - 1] == y {
                row[j + 1] = row[j + 1].min(older[j - 1] + 1);
            }
        }
        last = Some(y);
        std::mem::swap(&mut older, &mut prev);
        std::mem::swap(&mut prev, &mut row);
    }
    prev[cols.len()]
}

/// Unrestricted unit-cost Lowrance–Wagner distance, including adjacent swaps.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let cols: Vec<_> = b.chars().collect();
    let (m, n) = (a.chars().count(), cols.len());
    let mut d = vec![vec![0; n + 1]; m + 1];
    d[0] = (0..=n).collect();
    let mut last_row: HashMap<char, usize> = HashMap::new();
    for (i, x) in (1usize..).zip(a.chars()) {
        d[i][0] = i;
        let mut last_col = 0;
        for (j, &y) in (1usize..).zip(&cols) {
            let mut cost =
                (d[i - 1][j - 1] + usize::from(x != y)).min(1 + d[i - 1][j].min(d[i][j - 1]));
            if let Some(&r) = last_row.get(&y) {
                if last_col > 0 {
                    // Delete intervening scalars, transpose, then insert the gap.
                    cost = cost.min(d[r - 1][last_col - 1] + (i - r - 1) + 1 + (j - last_col - 1));
                }
            }
            if x == y {
                last_col = j;
            }
            d[i][j] = cost;
        }
        last_row.insert(x, i);
    }
    d[m][n]
}

#[derive(Clone, Copy)]
struct Word {
    positive: u64,
    negative: u64,
}

impl Word {
    const INITIAL: Self = Self {
        positive: !0,
        negative: 0,
    };

    // Treat all words as one little-endian bit vector. The addition and
    // both horizontal shifts carry independently across each word boundary.
    fn advance(&mut self, eq: u64, carry: &mut Carry) -> Self {
        let Self {
            positive: p,
            negative: n,
        } = *self;
        let vertical = eq | n;
        let (sum, c1) = (eq & p).overflowing_add(p);
        let (sum, c2) = sum.overflowing_add(u64::from(carry.add));
        let horizontal = (sum ^ p) | eq;
        let plus = n | !(horizontal | p);
        let minus = p & horizontal;
        let shifted_plus = (plus << 1) | carry.plus;
        let shifted_minus = (minus << 1) | carry.minus;
        *carry = Carry {
            add: c1 || c2,
            plus: plus >> 63,
            minus: minus >> 63,
        };
        self.positive = shifted_minus | !(vertical | shifted_plus);
        self.negative = shifted_plus & vertical;
        Self {
            positive: plus,
            negative: minus,
        }
    }

    fn score(self, score: usize, top: u64) -> usize {
        score + usize::from(self.positive & top != 0) - usize::from(self.negative & top != 0)
    }
}

struct Carry {
    add: bool,
    plus: u64,
    minus: u64,
}
impl Carry {
    const START: Self = Self {
        add: false,
        plus: 1,
        minus: 0,
    };
}

/// Myers global Levenshtein distance. For a nonempty m-scalar pattern,
/// expected O(m + n ceil(m/64)) time and O(m) space with sparse masks.
pub fn myers_bitparallel(pattern: &str, text: &str) -> usize {
    let m = pattern.chars().count();
    if m == 0 {
        return text.chars().count();
    }
    let top = 1 << ((m - 1) % 64);
    let mut score = m;
    if m <= 64 {
        let mut masks = HashMap::new();
        for (i, c) in pattern.chars().enumerate() {
            *masks.entry(c).or_insert(0u64) |= 1u64 << i;
        }
        let mut word = Word::INITIAL;
        for c in text.chars() {
            let mut carry = Carry::START;
            score = word
                .advance(*masks.get(&c).unwrap_or(&0), &mut carry)
                .score(score, top);
        }
    } else {
        let mut masks = HashMap::new();
        for (i, c) in pattern.chars().enumerate() {
            *masks.entry((i / 64, c)).or_insert(0u64) |= 1u64 << (i % 64);
        }
        let mut words = vec![Word::INITIAL; m.div_ceil(64)];
        for c in text.chars() {
            let mut carry = Carry::START;
            let mut delta = Word::INITIAL;
            for (i, word) in words.iter_mut().enumerate() {
                delta = word.advance(*masks.get(&(i, c)).unwrap_or(&0), &mut carry);
            }
            score = delta.score(score, top);
        }
    }
    score
}

struct Node {
    symbol: String,
    children: BTreeMap<usize, usize>,
}

/// Insertion-ordered arena with one edge per distinct distance at each node.
#[derive(Default)]
pub struct BkTree {
    nodes: Vec<Node>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct QueryResult<'a> {
    /// Ordered by increasing distance, then lexicographically by symbol.
    pub matches: Vec<(usize, &'a str)>,
    pub nodes_visited: usize,
}

impl BkTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns false for a duplicate.
    pub fn insert(&mut self, symbol: impl Into<String>) -> bool {
        let symbol = symbol.into();
        let next = self.nodes.len();
        let mut index = 0;
        while let Some(node) = self.nodes.get_mut(index) {
            let distance = wagner_fischer(&symbol, &node.symbol);
            if distance == 0 {
                return false;
            }
            index = *node.children.entry(distance).or_insert(next);
        }
        self.nodes.push(Node {
            symbol,
            children: BTreeMap::new(),
        });
        true
    }

    pub fn query(&self, term: &str, max_dist: usize) -> QueryResult<'_> {
        let mut matches = Vec::new();
        let mut nodes_visited = 0;
        let mut stack = Vec::new();
        if let Some(root) = self.nodes.first() {
            stack.push(root);
        }
        while let Some(node) = stack.pop() {
            nodes_visited += 1;
            let d = wagner_fischer(term, &node.symbol);
            if d <= max_dist {
                matches.push((d, node.symbol.as_str()));
            }
            // Every descendant under edge e is exactly e from this node.
            // By reverse triangle inequality it is at least |d-e| from term.
            let edges = d.saturating_sub(max_dist)..=d.saturating_add(max_dist);
            stack.extend(node.children.range(edges).map(|(_, &i)| &self.nodes[i]));
        }
        matches.sort_unstable();
        QueryResult {
            matches,
            nodes_visited,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    struct Rng(u64);
    impl Rng {
        fn pick(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn string(&mut self, limit: usize, unicode: bool) -> String {
            let alphabet = if unicode {
                "aβδ界文_🦀λ::9"
            } else {
                "abcXYZ_01::"
            };
            let chars: Vec<_> = alphabet.chars().collect();
            (0..self.pick(limit + 1))
                .map(|_| chars[self.pick(chars.len())])
                .collect()
        }
    }

    fn check(a: &str, b: &str, d: usize) {
        assert_eq!(wagner_fischer(a, b), d);
        assert_eq!(myers_bitparallel(a, b), d, "{a:?} {b:?}");
        assert_eq!(banded_ukkonen(a, b, d), Some(d));
        assert_eq!(banded_ukkonen(a, b, usize::MAX), Some(d));
        if d > 0 {
            assert_eq!(banded_ukkonen(a, b, d - 1), None);
        }
    }

    #[test]
    fn empty_inputs() {
        check("", "", 0);
        check("", "λ字", 2);
        check("λ字", "", 2);
        assert_eq!(damerau_levenshtein("", "🦀"), 1);
        assert_eq!(optimal_string_alignment("abc", ""), 3);
    }

    #[test]
    fn identical_inputs() {
        let s = "α_界".repeat(90);
        check(&s, &s, 0);
        assert_eq!(damerau_levenshtein(&s, &s), 0);
    }

    #[test]
    fn scalar_costs() {
        check("kitten", "sitting", 3);
        check("λ::文", "λ::🦀", 1);
        check("é", "e\u{301}", 2);
    }

    #[test]
    fn band_rejects_length_and_prefix_gaps() {
        assert_eq!(banded_ukkonen("a", "aaaa", 2), None);
        assert_eq!(banded_ukkonen("xxxshared", "yyyshared", 1), None);
        check("abcdef", "zabcde", 2);
    }

    #[test]
    fn word_boundaries() {
        for n in [1, 63, 64, 65, 127, 128, 129, 192, 257] {
            let a = "λ".repeat(n);
            check(&a, "", n);
            check(&a, &format!("界{a}"), 1);
            check(&a, &format!("{}x", "λ".repeat(n - 1)), 1);
            check(&a, &"x".repeat(n), n);
        }
    }

    #[test]
    fn long_carry_chains() {
        let a = "a".repeat(1025);
        check(&a, &"a".repeat(1000), 25);
        check(&a, &format!("{}b{}", "a".repeat(64), "a".repeat(960)), 1);
    }

    #[test]
    fn randomized_three_way_agreement() {
        let mut rng = Rng(0x14d_12345678);
        for i in 0..2000 {
            let a = rng.string(157, i % 2 == 0);
            let b = rng.string(157, i % 2 == 0);
            let d = wagner_fischer(&a, &b);
            assert_eq!(myers_bitparallel(&a, &b), d, "pair {i}");
            assert_eq!(banded_ukkonen(&a, &b, d), Some(d), "pair {i}");
            let k = rng.pick(158);
            assert_eq!(banded_ukkonen(&a, &b, k), (d <= k).then_some(d), "pair {i}");
        }
    }

    #[test]
    fn swaps_cost_one() {
        for (a, b) in [("ab", "ba"), ("a界λx", "aλ界x"), ("aabb", "abab")] {
            assert_eq!(wagner_fischer(a, b), 2);
            assert_eq!(damerau_levenshtein(a, b), 1);
            assert_eq!(optimal_string_alignment(a, b), 1);
        }
    }

    #[test]
    fn unrestricted_swap_then_insertion() {
        for (a, b) in [("ca", "abc"), ("abc", "ca"), ("λ界", "界_λ")] {
            assert_eq!(damerau_levenshtein(a, b), 2);
            assert_eq!(optimal_string_alignment(a, b), 3);
        }
    }

    #[test]
    fn repeated_symbols_and_multiple_swaps() {
        assert_eq!(damerau_levenshtein("aabbcc", "ababcc"), 1);
        assert_eq!(damerau_levenshtein("abcd", "badc"), 2);
        assert_eq!(damerau_levenshtein("aca", "aabc"), 2);
    }

    #[test]
    fn metric_axioms_on_500_triples() {
        let mut rng = Rng(0x14d_cafe);
        for i in 0..500 {
            let a = rng.string(12, true);
            let b = rng.string(12, true);
            let c = rng.string(12, true);
            for distance in [wagner_fischer, damerau_levenshtein] {
                // usize guarantees non-negativity. Check all three orientations.
                let mut sides = [0; 3];
                for (side, (x, y)) in sides.iter_mut().zip([(&a, &b), (&b, &c), (&c, &a)]) {
                    *side = distance(x, y);
                    assert_eq!(distance(x, x), 0);
                    assert_eq!(*side == 0, x == y);
                    assert_eq!(*side, distance(y, x));
                }
                sides.sort_unstable();
                assert!(sides[2] <= sides[0] + sides[1], "triple {i}");
            }
        }
    }

    #[test]
    fn empty_tree() {
        let tree = BkTree::new();
        let result = tree.query("", 3);
        assert!(result.matches.is_empty());
        assert_eq!(result.nodes_visited, 0);
    }

    #[test]
    fn duplicate_symbols() {
        let mut tree = BkTree::new();
        for s in ["λ", "", "lambda"] {
            assert!(tree.insert(s));
            assert!(!tree.insert(s));
        }
        let result = tree.query("", usize::MAX);
        assert_eq!(result.matches, [(0, ""), (1, "λ"), (6, "lambda")]);
        assert_eq!(result.nodes_visited, 3);
    }

    #[test]
    fn exact_lookup() {
        let mut tree = BkTree::new();
        for s in ["foo", "food", "Foo", "fool"] {
            tree.insert(s);
        }
        assert_eq!(tree.query("Foo", 0).matches, [(0, "Foo")]);
        assert!(tree.query("fo", 0).matches.is_empty());
    }

    #[test]
    fn ordered_matches_and_inclusive_edges() {
        let mut tree = BkTree::new();
        for s in ["", "cats", "cut", "at", "cat", "bat"] {
            tree.insert(s);
        }
        assert_eq!(
            tree.query("cat", 1).matches,
            [(0, "cat"), (1, "at"), (1, "bat"), (1, "cats"), (1, "cut")]
        );
    }

    #[test]
    fn far_root_still_routes_to_close_descendant() {
        let mut tree = BkTree::new();
        for s in ["abcdef", "abcde", "λ", "λβ"] {
            tree.insert(s);
        }
        let result = tree.query("λ", 1);
        assert_eq!(result.matches, [(0, "λ"), (1, "λβ")]);
        assert_eq!(result.nodes_visited, 3);
    }

    #[test]
    fn randomized_tree_matches_scan_and_prunes() {
        let mut rng = Rng(0xbadc0ffee);
        let verbs = [
            "get",
            "set",
            "read",
            "write",
            "parse",
            "initialize",
            "is",
            "find",
            "remove",
            "validate",
        ];
        let nouns = [
            "id",
            "key",
            "user",
            "config",
            "file",
            "index",
            "token",
            "connection",
            "cache",
            "文",
            "δ",
            "path",
        ];
        let mut unique = BTreeSet::new();
        let mut vocab = Vec::new();
        let mut tree = BkTree::new();
        while vocab.len() < 1500 {
            let verb = verbs[rng.pick(verbs.len())];
            let noun = nouns[rng.pick(nouns.len())];
            let s = format!("{verb}_{noun}_{}", rng.pick(100));
            if unique.insert(s.clone()) {
                assert!(tree.insert(&s));
                vocab.push(s);
            }
        }
        let mut visits = 0;
        let mut samples = 0;
        for i in 0..500 {
            let k = i % 4;
            let mut term = vocab[rng.pick(vocab.len())].clone();
            match rng.pick(4) {
                0 => term.push('x'),
                1 => {
                    term.remove(0);
                }
                2 => term = rng.string(18, true),
                _ => {}
            }
            let mut expected = Vec::new();
            for s in &vocab {
                let d = wagner_fischer(&term, s);
                if d <= k {
                    expected.push((d, s.as_str()));
                }
            }
            expected.sort_unstable();
            let result = tree.query(&term, k);
            assert_eq!(result.matches, expected, "query {i} {term:?}");
            if k == 1 {
                samples += 1;
                visits += result.nodes_visited;
            }
        }
        eprintln!("radius 1: {visits} visits across {samples} queries");
        assert!(5 * visits < 2 * samples * vocab.len());
    }
}
