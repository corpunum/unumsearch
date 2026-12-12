// SPDX-License-Identifier: Apache-2.0
//! Case-sensitive, in-memory reference planner. A plan is necessary for a
//! match, never sufficient in general. No posting contains position data.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

pub type Trigram = [u8; 3];

pub fn trigrams(text: &str) -> impl Iterator<Item = Trigram> + '_ {
    text.as_bytes().windows(3).map(|w| [w[0], w[1], w[2]])
}

#[derive(Clone, Debug)]
pub enum Query {
    Literal(String),
    /// Each child occurs somewhere within the same span, in any order.
    And(Vec<Query>),
    Or(Vec<Query>),
    /// Adjacent spans. Insert Wildcard for a gap of zero or more characters.
    Seq(Vec<Query>),
    Wildcard,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Plan {
    All,
    Empty,
    Gram(Trigram),
    And(Vec<Plan>),
    Or(Vec<Plan>),
}

fn literal(text: &str) -> Plan {
    Plan::And(trigrams(text).map(Plan::Gram).collect())
}

impl Query {
    /// Structural induction: a literal implies every window (vacuously
    /// true below three bytes). And and Seq imply every child, Or implies
    /// at least one. Only adjacent literals guarantee boundary windows.
    pub fn raw_plan(&self) -> Plan {
        match self {
            Self::Literal(s) => literal(s),
            Self::Wildcard => Plan::All,
            Self::And(xs) => Plan::And(xs.iter().map(Self::raw_plan).collect()),
            Self::Or(xs) => Plan::Or(xs.iter().map(Self::raw_plan).collect()),
            Self::Seq(xs) => {
                let mut parts = Vec::new();
                let mut run = String::new();
                for x in xs {
                    if let Self::Literal(s) = x {
                        run.push_str(s);
                    } else {
                        if !run.is_empty() {
                            parts.push(literal(&run));
                            run.clear();
                        }
                        parts.push(x.raw_plan());
                    }
                }
                if !run.is_empty() {
                    parts.push(literal(&run));
                }
                Plan::And(parts)
            }
        }
    }

    pub fn compile(&self) -> Plan {
        self.raw_plan().simplify()
    }

    /// Independent substring oracle. All offsets are UTF-8 boundaries.
    pub fn matches(&self, text: &str) -> bool {
        match self {
            Self::Literal(s) => text.contains(s),
            Self::Wildcard => true,
            Self::And(xs) => xs.iter().all(|x| x.matches(text)),
            Self::Or(xs) => xs.iter().any(|x| x.matches(text)),
            Self::Seq(_) => boundaries(text).any(|i| !self.ends(&text[i..]).is_empty()),
        }
    }

    // All possible ends for a match anchored at byte zero. Keep alternatives
    // through concatenation so a greedy gap cannot hide a valid suffix.
    fn ends(&self, text: &str) -> BTreeSet<usize> {
        match self {
            Self::Literal(s) => text.starts_with(s).then_some(s.len()).into_iter().collect(),
            Self::Wildcard => boundaries(text).collect(),
            Self::And(_) => boundaries(text)
                .filter(|&i| self.matches(&text[..i]))
                .collect(),
            Self::Or(xs) => xs.iter().flat_map(|x| x.ends(text)).collect(),
            Self::Seq(xs) => {
                let mut positions = BTreeSet::from([0]);
                for x in xs {
                    let mut next = BTreeSet::new();
                    for i in positions {
                        next.extend(x.ends(&text[i..]).into_iter().map(|j| i + j));
                    }
                    positions = next;
                }
                positions
            }
        }
    }
}

fn boundaries(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.char_indices().map(|(i, _)| i).chain([text.len()])
}

impl Plan {
    pub fn simplify(self) -> Self {
        let and = matches!(self, Self::And(_));
        let (Self::And(xs) | Self::Or(xs)) = self else {
            return self;
        };
        let (identity, absorbing) = if and {
            (Self::All, Self::Empty)
        } else {
            (Self::Empty, Self::All)
        };
        let mut terms = BTreeSet::new();
        for x in xs {
            let term = x.simplify();
            if term == absorbing {
                return absorbing;
            }
            if term == identity {
                continue;
            }
            match term {
                Self::And(inner) if and => terms.extend(inner),
                Self::Or(inner) if !and => terms.extend(inner),
                other => {
                    terms.insert(other);
                }
            }
        }
        match terms.len() {
            0 => identity,
            1 => terms.pop_first().unwrap(),
            _ if and => Self::And(terms.into_iter().collect()),
            _ => Self::Or(terms.into_iter().collect()),
        }
    }

    /// Direct Boolean interpretation, independent of posting execution.
    pub fn accepts(&self, grams: &BTreeSet<Trigram>) -> bool {
        match self {
            Self::All => true,
            Self::Empty => false,
            Self::Gram(t) => grams.contains(t),
            Self::And(xs) => xs.iter().all(|x| x.accepts(grams)),
            Self::Or(xs) => xs.iter().any(|x| x.accepts(grams)),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PostingError {
    NotStrictlyIncreasing,
    NoLists,
}

/// Validate once before running any algorithm. Validation is linear and
/// excluded from the count of key comparisons during intersection.
#[derive(Clone, Copy, Debug)]
pub struct Posting<'a>(&'a [u32]);

impl<'a> Posting<'a> {
    pub fn new(ids: &'a [u32]) -> Result<Self, PostingError> {
        if ids.windows(2).any(|w| w[0] >= w[1]) {
            return Err(PostingError::NotStrictlyIncreasing);
        }
        Ok(Self(ids))
    }
}

#[derive(Default, Debug)]
pub struct Intersection {
    pub ids: Vec<u32>,
    pub comparisons: u64,
}

impl Intersection {
    fn compare(&mut self, a: u32, b: u32) -> Ordering {
        self.comparisons += 1;
        a.cmp(&b)
    }

    // Return the first index >= target, or len. Probe offsets 1,2,4,...
    // then bisect the bracket. A distance d costs O(1 + log(d+1)).
    fn seek(&mut self, ids: &[u32], target: u32) -> usize {
        let mut lo = 0;
        let mut hi = 1;
        while hi < ids.len() && self.compare(ids[hi], target).is_lt() {
            lo = hi + 1;
            hi *= 2;
        }
        hi = hi.min(ids.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.compare(ids[mid], target).is_lt() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
}

pub fn linear(a: Posting<'_>, b: Posting<'_>) -> Intersection {
    let (mut i, mut j) = (0, 0);
    let mut out = Intersection::default();
    while i < a.0.len() && j < b.0.len() {
        match out.compare(a.0[i], b.0[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                out.ids.push(a.0[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Monotone seeks cover at most n positions in total, so m <= n probes
/// cost O(m log(1 + n/m)) comparisons.
pub fn galloping(a: Posting<'_>, b: Posting<'_>) -> Intersection {
    let (short, mut long) = if a.0.len() <= b.0.len() {
        (a.0, b.0)
    } else {
        (b.0, a.0)
    };
    let mut out = Intersection::default();
    for &id in short {
        long = &long[out.seek(long, id)..];
        let Some(&head) = long.first() else { break };
        if out.compare(head, id).is_eq() {
            out.ids.push(id);
            long = &long[1..];
        }
    }
    out
}

/// Cycle through cursors, raising the target on overshoot. A full cycle
/// of agreement proves membership. Only the leading cursor needs advancing.
pub fn leapfrog(lists: &[Posting<'_>]) -> Result<Intersection, PostingError> {
    if lists.is_empty() {
        return Err(PostingError::NoLists);
    }
    let mut cursors: Vec<_> = lists.iter().map(|p| p.0).collect();
    cursors.sort_unstable_by_key(|p| p.len());
    let mut out = Intersection::default();
    let mut leader = 0;
    while let Some(&target) = cursors[leader].first() {
        let mut i = (leader + 1) % cursors.len();
        while i != leader {
            let ids = cursors[i];
            cursors[i] = &ids[out.seek(ids, target)..];
            let Some(&head) = cursors[i].first() else {
                return Ok(out);
            };
            if out.compare(head, target).is_gt() {
                break;
            }
            i = (i + 1) % cursors.len();
        }
        if i == leader {
            out.ids.push(target);
            cursors[leader] = &cursors[leader][1..];
        } else {
            leader = i;
        }
    }
    Ok(out)
}

/// Synthetic documents are numbered in input order.
pub struct Corpus<'a> {
    docs: &'a [&'a str],
    postings: BTreeMap<Trigram, Vec<u32>>,
}

#[derive(Default, Debug)]
pub struct Verification {
    pub matches: usize,
    pub false_negatives: usize,
    pub simplification_mismatches: usize,
    pub execution_mismatches: usize,
}

impl<'a> Corpus<'a> {
    pub fn new(docs: &'a [&'a str]) -> Self {
        let mut postings: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (i, doc) in docs.iter().enumerate() {
            let id = u32::try_from(i).expect("document ID exceeds u32");
            for gram in trigrams(doc).collect::<BTreeSet<_>>() {
                postings.entry(gram).or_default().push(id);
            }
        }
        Self { docs, postings }
    }

    /// Order children by increasing upper bound on result cardinality.
    pub fn plan(&self, query: &Query) -> Plan {
        let mut plan = query.compile();
        self.order(&mut plan);
        plan
    }

    fn order(&self, plan: &mut Plan) -> usize {
        let n = self.docs.len();
        let and = matches!(plan, Plan::And(_));
        match plan {
            Plan::Empty => 0,
            Plan::All => n,
            Plan::Gram(t) => self.postings.get(t).map_or(0, Vec::len),
            Plan::And(xs) | Plan::Or(xs) => {
                let mut costs: Vec<_> = xs.drain(..).map(|mut x| (self.order(&mut x), x)).collect();
                costs.sort_by_key(|x| x.0);
                let bound = if and {
                    costs.first().map_or(n, |x| x.0)
                } else {
                    costs
                        .iter()
                        .fold(0usize, |sum, x| sum.saturating_add(x.0))
                        .min(n)
                };
                xs.extend(costs.into_iter().map(|(_, x)| x));
                bound
            }
        }
    }

    pub fn candidates(&self, plan: &Plan) -> Vec<u32> {
        self.execute(plan).into_owned()
    }

    fn execute(&self, plan: &Plan) -> Cow<'_, [u32]> {
        match plan {
            Plan::All => Cow::Owned((0..self.docs.len()).map(|i| i as u32).collect()),
            Plan::Empty => Cow::Borrowed(&[]),
            Plan::Gram(t) => Cow::Borrowed(self.postings.get(t).map_or(&[], Vec::as_slice)),
            Plan::Or(xs) => {
                let mut union = BTreeSet::new();
                for x in xs {
                    union.extend(self.execute(x).iter().copied());
                }
                Cow::Owned(union.into_iter().collect())
            }
            Plan::And(xs) if xs.is_empty() => self.execute(&Plan::All),
            Plan::And(xs) => {
                let mut parts = Vec::new();
                for x in xs {
                    let part = self.execute(x);
                    if part.is_empty() {
                        return Cow::Borrowed(&[]);
                    }
                    parts.push(part);
                }
                // Corpus construction and every operator preserve sorted uniqueness.
                let lists: Vec<_> = parts.iter().map(|p| Posting(p)).collect();
                Cow::Owned(leapfrog(&lists).expect("nonempty conjunction").ids)
            }
        }
    }

    pub fn verify(&self, query: &Query) -> Verification {
        let raw = query.raw_plan();
        let plan = self.plan(query);
        let ids = self.candidates(&plan);
        let mut result = Verification::default();
        for (i, doc) in self.docs.iter().enumerate() {
            let grams = trigrams(doc).collect();
            let accepted = plan.accepts(&grams);
            let found = ids.binary_search(&(i as u32)).is_ok();
            result.simplification_mismatches += usize::from(raw.accepts(&grams) != accepted);
            result.execution_mismatches += usize::from(accepted != found);
            if query.matches(doc) {
                result.matches += 1;
                result.false_negatives += usize::from(!found);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Query::{And, Or, Seq, Wildcard};

    fn lit(s: &str) -> Query {
        Query::Literal(s.into())
    }

    const DOCS: &[&str] = &[
        "",
        "fn main() {}",
        "let x = 42;",
        "pub fn add(x: u32) -> u32 { x + 1 }",
        "const π: f64 = 3.14;",
        "// αβγ → κόσμος",
        "println!(\"🚀✨\");",
        "let κόσμος = \"🌍\";",
        "if a ≤ b { ok() }",
        "abc xyz abc",
        "xyzabc",
        "ab",
        "α🚀β",
        "fn 🚀() { /* β */ }",
        "aaaaa",
        "foo\nbar",
        "ABC",
        "abc bcd",
    ];

    #[test]
    fn short_literals() {
        for s in ["a", "ab", "π"] {
            assert_eq!(lit(s).compile(), Plan::All);
        }
    }

    #[test]
    fn empty_literal() {
        assert_eq!(lit("").compile(), Plan::All);
        assert!(lit("").matches(""));
    }

    #[test]
    fn byte_windows() {
        assert_eq!(
            trigrams("🚀").collect::<Vec<_>>(),
            [[240, 159, 154], [159, 154, 128]]
        );
        assert_eq!(trigrams("αβγ").count(), 4);
        assert_eq!(trigrams("ABC").next(), Some(*b"ABC"));
    }

    #[test]
    fn adjacent_literals() {
        let q = Seq(vec![lit("a"), lit("bc")]);
        assert_eq!(q.compile(), Plan::Gram(*b"abc"));
        assert!(!q.matches("a bc"));
        assert!(q.matches("xxabc"));
    }

    #[test]
    fn gaps_and_order() {
        let q = Seq(vec![lit("foo"), Wildcard, lit("bar")]);
        assert!(q.matches("foobar"));
        assert!(q.matches("foo\n🚀bar"));
        assert!(!q.matches("barfoo"));
        assert_eq!(q.compile(), And(vec![lit("foo"), lit("bar")]).compile());
    }

    #[test]
    fn nested_sequence_alternatives() {
        let q = Seq(vec![Or(vec![lit("α🚀"), lit("α")]), lit("🚀β")]);
        assert!(q.matches("α🚀β"));
        assert!(!q.matches("αβ"));
        assert!(!Seq(vec![lit("aa"), lit("aa")]).matches("aaa"));
    }

    #[test]
    fn empty_operators() {
        for q in [And(vec![]), Seq(vec![])] {
            assert!(q.matches(""));
            assert_eq!(q.compile(), Plan::All);
        }
        assert!(!Or(vec![]).matches("abc"));
        assert_eq!(Or(vec![]).compile(), Plan::Empty);
    }

    #[test]
    fn absorbing_and_neutral() {
        let a = lit("abc");
        assert_eq!(Or(vec![a.clone(), Wildcard]).compile(), Plan::All);
        assert_eq!(And(vec![a.clone(), Or(vec![])]).compile(), Plan::Empty);
        assert_eq!(And(vec![a.clone(), Wildcard]).compile(), a.compile());
        assert_eq!(Or(vec![a.clone(), Or(vec![])]).compile(), a.compile());
    }

    #[test]
    fn flatten_and_deduplicate() {
        let q = Or(vec![lit("aaaa"), Or(vec![lit("aaa"), lit("aaaaa")])]);
        assert_eq!(q.compile(), Plan::Gram(*b"aaa"));
    }

    #[test]
    fn rare_first() {
        let corpus = Corpus::new(&["abc xyz", "abc", "abc"]);
        let p = corpus.plan(&And(vec![lit("abc"), lit("xyz")]));
        assert_eq!(
            p,
            Plan::And(vec![lit("xyz").compile(), lit("abc").compile()])
        );
        assert_eq!(corpus.candidates(&p), [0]);
    }

    #[test]
    fn positions_are_only_checked_by_oracle() {
        let corpus = Corpus::new(&["abc bcd", "abcd"]);
        let q = lit("abcd");
        assert_eq!(corpus.candidates(&q.compile()), [0, 1]);
        assert_eq!(corpus.verify(&q).matches, 1);
    }

    struct Rng(u64);
    impl Rng {
        fn pick(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 as usize % n
        }

        fn query(&mut self, depth: usize) -> Query {
            const WORDS: &[&str] = &[
                "",
                "x",
                "fn ",
                "main",
                "abc",
                "xyz",
                "let",
                "u32",
                "🚀",
                "π",
                "αβ",
                "κόσμος",
                "→",
                "≤",
                "🌍",
                "foo",
                "bar",
                "aaa",
                "absent",
                "ABC",
                "()",
            ];
            let op = self.pick(8);
            if depth == 0 || op < 3 {
                return lit(WORDS[self.pick(WORDS.len())]);
            }
            if op == 3 {
                return Wildcard;
            }
            let mut children: Vec<_> = (0..2 + self.pick(2))
                .map(|_| self.query(depth - 1))
                .collect();
            match op {
                4 => And(children),
                5 => Or(children),
                _ => {
                    if op == 6 {
                        children.insert(1, Wildcard);
                    }
                    Seq(children)
                }
            }
        }
    }

    #[test]
    fn randomized_soundness_and_equivalence() {
        let mut rng = Rng(0x05ee_d11c);
        let corpus = Corpus::new(DOCS);
        let mut hits = 0;
        for q in std::iter::repeat_with(|| rng.query(3))
            .filter(|q| matches!(q, And(_) | Or(_) | Seq(_)))
            .take(750)
        {
            let v = corpus.verify(&q);
            assert_eq!(v.false_negatives, 0, "{q:?}");
            assert_eq!(v.simplification_mismatches, 0, "{q:?}");
            assert_eq!(v.execution_mismatches, 0, "{q:?}");
            assert_eq!(
                corpus.candidates(&q.raw_plan()),
                corpus.candidates(&corpus.plan(&q)),
                "{q:?}"
            );
            hits += v.matches;
        }
        assert!(hits > 500);
    }

    fn posting(ids: &[u32]) -> Posting<'_> {
        Posting::new(ids).unwrap()
    }

    #[test]
    fn invalid_postings() {
        for ids in [[1, 1], [9, 2]] {
            assert_eq!(
                Posting::new(&ids).unwrap_err(),
                PostingError::NotStrictlyIncreasing
            );
        }
    }

    #[test]
    fn zero_lists() {
        assert_eq!(leapfrog(&[]).unwrap_err(), PostingError::NoLists);
    }

    #[test]
    fn one_list() {
        assert_eq!(
            leapfrog(&[posting(&[0, 7, u32::MAX])]).unwrap().ids,
            [0, 7, u32::MAX]
        );
    }

    #[test]
    fn skew_comparison_counts() {
        let dense: Vec<_> = (0..100_000).collect();
        let sparse: Vec<_> = (1..=10).map(|i| i * 10_000 - 1).collect();
        let (a, b) = (posting(&dense), posting(&sparse));
        let baseline = linear(a, b);
        assert_eq!(baseline.comparisons, 100_000);
        for result in [galloping(a, b), galloping(b, a), leapfrog(&[a, b]).unwrap()] {
            assert_eq!(result.ids, sparse);
            assert!(result.comparisons < baseline.comparisons);
            eprintln!("{} vs {}", result.comparisons, baseline.comparisons);
        }
    }

    fn check(lists: &[Vec<u32>]) {
        let inputs: Vec<_> = lists.iter().map(|v| posting(v)).collect();
        let expected: Vec<_> = lists[0]
            .iter()
            .copied()
            .filter(|id| lists[1..].iter().all(|v| v.binary_search(id).is_ok()))
            .collect();
        for algorithm in [linear, galloping] {
            let actual = inputs[1..]
                .iter()
                .fold(lists[0].clone(), |acc, &b| algorithm(posting(&acc), b).ids);
            assert_eq!(actual, expected);
        }
        assert_eq!(leapfrog(&inputs).unwrap().ids, expected);
    }

    #[test]
    fn extreme_keys() {
        check(&[
            vec![0, 1, u32::MAX],
            vec![0, 3, u32::MAX],
            vec![0, u32::MAX],
        ]);
    }

    #[test]
    fn randomized_intersections() {
        let mut rng = Rng(0xc0ffee);
        for case in 0..1000 {
            let k = 2 + rng.pick(5);
            let mut lists: Vec<Vec<u32>> = (0..k)
                .map(|_| (0..128).filter(|_| rng.pick(2) == 0).collect())
                .collect();
            match case % 8 {
                0 => lists[rng.pick(k)].clear(),
                1 => lists[rng.pick(k)] = vec![rng.pick(128) as u32],
                2 => lists[1].iter_mut().for_each(|id| *id += 128),
                3 => lists = vec![lists[0].clone(); k],
                4 => {
                    lists[0] = (0..10_000).collect();
                    lists[1] = vec![rng.pick(10000) as u32];
                }
                _ => {}
            }
            check(&lists);
        }
    }
}
