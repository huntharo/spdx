//! Transpose the catalog's multiset of adjacent words once per scanner.
//! Rows borrow the immutable Store. Query counts are local to each scan.
use super::{IdentifiedLicense, LicenseType, ScanResult, Store, TextData};
use crate::detection::ngram::{NgramSet, word_pairs};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Index<'a> {
    docs: Vec<IdentifiedLicense<'a>>,
    // A posting records a document number and its multiplicity for this pair.
    pairs: HashMap<&'a str, Vec<(usize, u32)>>,
}

impl<'a> Index<'a> {
    fn add(&mut self, name: &'a str, kind: LicenseType, data: &'a TextData) {
        let i = self.docs.len();
        self.docs.push(IdentifiedLicense { name, kind, data });
        for (pair, &count) in &data.match_data {
            self.pairs
                .entry(pair)
                .or_insert_with(|| Vec::with_capacity(1))
                .push((i, count));
        }
    }

    pub(super) fn build(store: &'a Store) -> Self {
        let mut result = Self::default();
        for (name, entry) in store.iter() {
            result.add(name, LicenseType::Original, &entry.original);
            for text in &entry.alternates {
                result.add(name, LicenseType::Alternate, text);
            }
            for text in &entry.headers {
                result.add(name, LicenseType::Header, text);
            }
        }
        result
    }

    pub(super) fn find(&self, text: &TextData, threshold: f32) -> Option<ScanResult<'a>> {
        let query = &text.match_data;
        if self.docs.is_empty() || query.size > u32::MAX as usize {
            return None;
        }
        let mut hits = vec![0u32; self.docs.len()];
        for (pair, &count) in query {
            if let Some(list) = self.pairs.get(pair.as_str()) {
                for &(i, freq) in list {
                    hits[i] += freq.min(count);
                }
            }
        }
        self.finish(hits, query.len(), query.n, threshold)
    }

    pub(super) fn stream(&self, text: &str, threshold: f32) -> Option<ScanResult<'a>> {
        if self.docs.is_empty() || text.len() > u32::MAX as usize {
            return None;
        }
        let mut size = 0;
        let mut counts = HashMap::new();
        // Unknown pairs contribute to the denominator but need no storage.
        for pair in word_pairs(text) {
            size += 1;
            if let Some(postings) = self.pairs.get(pair) {
                counts.entry(pair).or_insert((postings, 0u32)).1 += 1;
            }
        }
        let mut hits = vec![0u32; self.docs.len()];
        for (postings, count) in counts.into_values() {
            for &(i, freq) in postings {
                hits[i] += freq.min(count);
            }
        }
        self.finish(hits, size, 2, threshold)
    }

    fn finish(&self, hits: Vec<u32>, size: usize, n: u8, threshold: f32) -> Option<ScanResult<'a>> {
        let mut score = 0.0;
        let mut winner = None;
        for (doc, overlap) in self.docs.iter().zip(hits) {
            let known = &doc.data.match_data;
            if overlap == 0 || known.is_empty() || known.n != n {
                continue;
            }
            let value = NgramSet::dice_score(overlap, size, known.len());
            if value > score {
                score = value;
                winner = Some(*doc);
            } else if value == score {
                winner = None;
            }
        }
        // An above-threshold tie could expose unstable-sort ordering. Delegate.
        let license = if score > threshold {
            Some(winner?)
        } else {
            None
        };
        Some(ScanResult {
            score,
            license,
            containing: vec![],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detection::scan::{ScanMode, Scanner};

    fn same_result(expected: ScanResult<'_>, got: ScanResult<'_>) {
        fn identity(license: IdentifiedLicense<'_>) -> (&str, LicenseType, *const TextData) {
            (license.name, license.kind, std::ptr::from_ref(license.data))
        }

        assert_eq!(expected.score.to_bits(), got.score.to_bits());
        assert_eq!(expected.license.map(identity), got.license.map(identity));
        assert_eq!(expected.containing.len(), got.containing.len());
        for (a, b) in expected.containing.iter().zip(&got.containing) {
            assert_eq!(a.score.to_bits(), b.score.to_bits());
            assert_eq!(identity(a.license), identity(b.license));
            assert_eq!(a.line_range, b.line_range);
        }
    }

    fn indexed(store: &Store, threshold: f32) -> Scanner<'_> {
        let scanner = Scanner::new(store).confidence_threshold(threshold);
        scanner.index.get_or_init(|| Index::build(store));
        scanner
    }

    fn compare(scanner: &Scanner<'_>, raw: &str) {
        let input = TextData::new(raw);
        let expected = scanner.analyze_elimination(&input);
        same_result(scanner.scan(&input), scanner.scan_str(raw));
        same_result(expected, scanner.scan(&input));
    }

    #[test]
    fn variants_counts_and_ties() {
        let mut store = Store::new();
        for (i, text) in ["a b a b a b", "c d", "c d", "ß hi world", "", "a a a b"]
            .iter()
            .enumerate()
        {
            store.add_license(i.to_string(), TextData::new(text));
        }
        store
            .add_variant("0", LicenseType::Header, TextData::new("first pair"))
            .unwrap();
        store
            .add_variant("0", LicenseType::Alternate, TextData::new("other pair"))
            .unwrap();
        let s = indexed(&store, 0.1);
        for text in [
            "",
            "x",
            "a b a b a b a b",
            "first pair",
            "other pair",
            "c d",
            "ß hi world",
        ] {
            compare(&s, text);
        }
        // All six-word inputs over two known tokens and an unknown token.
        for mut digits in 0..729 {
            let mut raw = String::new();
            for _ in 0..6 {
                raw.push_str(["a ", "b ", "x "][digits % 3]);
                digits /= 3;
            }
            compare(&s, &raw);
        }
        let index = s.index.get().unwrap();
        assert!(index.find(&TextData::new("c d"), 0.1).is_none());
        assert!(index.stream("c d", 0.1).is_none());
        assert!(index.stream("c d", 1.0).unwrap().license.is_none());
    }

    #[test]
    fn strict_threshold() {
        let mut store = Store::new();
        store.add_license("one".into(), TextData::new("a b"));
        for threshold in [
            f32::from_bits(0.5f32.to_bits() - 1),
            0.5,
            0.51,
            -1.0,
            f32::NAN,
        ] {
            let scanner = indexed(&store, threshold);
            compare(&scanner, "a b x y");
            compare(&scanner, "no hits");
            let result = scanner.scan_str("a b x y");
            assert_eq!(result.score, 0.5);
            assert_eq!(result.license.is_some(), threshold < 0.5);
        }
    }

    #[test]
    fn defer_setup_for_small_batches() {
        let mut store = Store::new();
        store.add_license("one".into(), TextData::new("a b"));
        let scanner = Scanner::new(&store);
        let input = TextData::new("a b");
        for _ in 0..32 {
            same_result(scanner.scan(&input), scanner.scan_str("a b"));
        }
        assert!(scanner.index.get().is_none());
        assert_eq!(scanner.scan_str("a b").score, 1.0);
        assert!(scanner.index.get().is_some());
    }

    #[test]
    fn concurrent_scans_share_setup() {
        let mut store = Store::new();
        store.add_license("one".into(), TextData::new("first second"));
        let scanner = Scanner::new(&store);
        scanner
            .calls
            .store(64, std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_eq!(scanner.scan_str("first second").score, 1.0);
                    assert_eq!(scanner.scan_str("no hits").score, 0.0);
                });
            }
        });
        assert!(scanner.index.get().is_some());
    }

    #[test]
    fn preserve_line_ranges() {
        let mut store = Store::new();
        store.add_license("one".into(), TextData::new("first second third"));
        let raw = "noise\nfirst\nsecond\nthird\ntail";
        for scanner in [
            Scanner::new(&store).optimize(true).shallow_limit(1.0),
            Scanner::with_scan_mode(&store, ScanMode::TopDown { step_size: 1 }),
        ] {
            let scanner = scanner.confidence_threshold(0.5);
            let expected = scanner.scan(&TextData::new(raw));
            assert!(!expected.containing.is_empty());
            same_result(expected, scanner.scan_str(raw));
            assert!(scanner.pair_index().is_none());
            assert_eq!(scanner.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        }
    }

    #[cfg(feature = "detection-inline-cache")]
    #[test]
    fn inline_catalog() {
        let store = Store::load_inline().unwrap();
        let scanner = indexed(&store, 0.1);
        for (_, entry) in store.iter() {
            for text in std::iter::once(&entry.original)
                .chain(&entry.headers)
                .chain(&entry.alternates)
            {
                same_result(scanner.analyze_elimination(text), scanner.scan(text));
            }
        }
    }

    #[cfg(all(feature = "text", feature = "detection-inline-cache"))]
    #[test]
    fn raw_catalog() {
        use crate::detection::preproc;
        let store = Store::load_inline().unwrap();
        let scanner = indexed(&store, 0.3);
        for &(_, raw) in crate::text::LICENSE_TEXTS {
            let lines = raw
                .split('\n')
                .map(|line| {
                    let mut out = std::borrow::Cow::Borrowed(line);
                    for op in &preproc::PREPROC_NORMALIZE {
                        out = op(out);
                    }
                    out.into_owned()
                })
                .collect::<Vec<_>>();
            let joined = lines.join("\n");
            let mut original = std::borrow::Cow::Borrowed(joined.as_str());
            for op in &preproc::PREPROC_AGGRESSIVE {
                original = op(original);
            }
            let input = TextData::new(raw);
            assert_eq!(input.lines_normalized, lines);
            assert_eq!(input.text_processed, original);
            same_result(scanner.analyze_elimination(&input), scanner.scan_str(raw));
        }
    }
}
