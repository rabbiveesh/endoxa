//! Keyword half of recall ranking: a BM25 index built per read over the beliefs in view.
//!
//! Embeddings alone rank a belief that shares the query's exact names (a ticket id, `search_v2`,
//! a table) below one that is merely about the same topic. Agents write keyword-style queries
//! (most recall queries are comma lists of names), so those names matter. On 134 rated recalls
//! from a live store, adding a BM25 share to the cosine took hits-in-the-top-10 recall from 0.56
//! to 0.66 and the first useful hit's reciprocal rank from 0.73 to 0.84.
//!
//! Tokens: identifiers split on case and `_ . / -` (and kept whole as well, so `search_v2`
//! matches `search v2`, `searchv2` and `SearchV2`), lowercased, stopwords out, a light suffix strip
//! (`bookings` and `booking` index alike). The index is a few milliseconds over a thousand claims, so it is
//! rebuilt on every read and never stored.

use std::collections::HashMap;

const STOP: &[&str] = &[
    "the", "a", "an", "and", "or", "of", "to", "in", "for", "on", "with", "is", "are", "be", "by", "at", "from", "as", "it",
    "this", "that", "how", "what", "which", "we", "our", "do", "does", "did", "when", "where", "why", "who", "use", "used",
    "using", "via", "not", "no", "only", "all", "any", "into", "out", "its", "after", "before", "then", "than", "also",
    "can", "should", "must",
];

fn stem(w: &str) -> String {
    for suf in ["ations", "ation", "ings", "ing", "edly", "ed", "ies", "es", "s", "ly"] {
        if w.len() > suf.len() + 3 && w.ends_with(suf) {
            let base = &w[..w.len() - suf.len()];
            return if suf == "ies" { format!("{base}y") } else { base.to_string() };
        }
    }
    w.to_string()
}

/// Split a camelCase run: a lowercase letter or digit followed by an uppercase letter starts a part.
fn camel_parts(raw: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut prev: Option<char> = None;
    for c in raw.chars() {
        if c == '_' || c == '.' || c == '/' || c == '-' {
            parts.push(String::new());
        } else {
            if c.is_ascii_uppercase() && prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit()) {
                parts.push(String::new());
            }
            parts.last_mut().unwrap().push(c.to_ascii_lowercase());
        }
        prev = Some(c);
    }
    parts.retain(|p| !p.is_empty());
    parts
}

/// The terms a text is indexed (or searched) under.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut raw = String::new();
    let flush = |raw: &mut String, out: &mut Vec<String>| {
        if raw.is_empty() {
            return;
        }
        let parts = camel_parts(raw);
        for p in &parts {
            if p.len() > 1 && !STOP.contains(&p.as_str()) {
                out.push(stem(p));
            }
        }
        if parts.len() > 1 {
            out.push(parts.concat());
        }
        raw.clear();
    };
    for c in text.chars() {
        let starts = c.is_ascii_alphanumeric();
        let continues = starts || matches!(c, '_' | '.' | '/' | '-');
        if (raw.is_empty() && starts) || (!raw.is_empty() && continues) {
            raw.push(c);
        } else {
            flush(&mut raw, &mut out);
        }
    }
    flush(&mut raw, &mut out);
    out
}

/// Whether `text` holds every term of `query`. A query of stopwords alone matches nothing.
pub fn holds_all(text: &str, query: &str) -> bool {
    let q = tokens(query);
    let t: std::collections::HashSet<String> = tokens(text).into_iter().collect();
    !q.is_empty() && q.iter().all(|w| t.contains(w))
}

/// How much two texts say in the same words: the share of their distinct terms they have in common (Dice), 0 to 1.
pub fn overlap(a: &str, b: &str) -> f32 {
    let [a, b] = [a, b].map(|t| tokens(t).into_iter().collect::<std::collections::HashSet<String>>());
    if a.is_empty() || b.is_empty() { 0.0 } else { 2.0 * a.intersection(&b).count() as f32 / (a.len() + b.len()) as f32 }
}

/// BM25 (k1 1.2, b 0.75) over a fixed set of documents.
pub struct Bm25 {
    docs: Vec<HashMap<String, usize>>,
    lens: Vec<usize>,
    df: HashMap<String, usize>,
    avg: f32,
}

impl Bm25 {
    pub fn new<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut docs = Vec::new();
        let mut lens = Vec::new();
        let mut df: HashMap<String, usize> = HashMap::new();
        for t in texts {
            let toks = tokens(t);
            lens.push(toks.len());
            let mut tf: HashMap<String, usize> = HashMap::new();
            for w in toks {
                *tf.entry(w).or_default() += 1;
            }
            for w in tf.keys() {
                *df.entry(w.clone()).or_default() += 1;
            }
            docs.push(tf);
        }
        let avg = if lens.is_empty() { 1.0 } else { (lens.iter().sum::<usize>() as f32 / lens.len() as f32).max(1.0) };
        Bm25 { docs, lens, df, avg }
    }

    /// One score per document, in input order.
    pub fn scores(&self, query: &str) -> Vec<f32> {
        let mut q = tokens(query);
        q.sort();
        q.dedup();
        let n = self.docs.len() as f32;
        let idf: Vec<(String, f32)> = q
            .into_iter()
            .filter_map(|w| self.df.get(&w).map(|&d| (w, (1.0 + (n - d as f32 + 0.5) / (d as f32 + 0.5)).ln())))
            .collect();
        self.docs
            .iter()
            .zip(&self.lens)
            .map(|(tf, &len)| {
                let norm = 1.2 * (0.25 + 0.75 * len.max(1) as f32 / self.avg);
                idf.iter()
                    .filter_map(|(w, idf)| tf.get(w).map(|&f| idf * f as f32 * 2.2 / (f as f32 + norm)))
                    .sum()
            })
            .collect()
    }
}

/// Keyword scores for `texts`, scaled so the best match is 1 (all 0 when nothing matches).
pub fn scaled(texts: &[&str], query: &str) -> Vec<f32> {
    let s = Bm25::new(texts.iter().copied()).scores(query);
    let max = s.iter().copied().fold(0.0, f32::max);
    if max <= 0.0 { vec![0.0; s.len()] } else { s.into_iter().map(|x| x / max).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_every_word_asked_for() {
        assert!(holds_all("the lint rules live in lint.toml", "what are the linting rules"));
        assert!(!holds_all("the lint rules live in lint.toml", "lint invoices"));
        assert!(!holds_all("how to do it", "how do we"), "stopwords ask for nothing");
    }

    #[test]
    fn identifiers_match_their_spelled_out_forms() {
        let t = tokens("searchV2 search_v2 Search V2 bookings");
        assert!(t.contains(&"search".to_string()));
        assert!(t.contains(&"v2".to_string()));
        assert!(t.contains(&"searchv2".to_string()));
        assert_eq!(tokens("bookings"), tokens("booking"));
        assert!(!t.contains(&"the".to_string()));
        assert_eq!(tokens("seasonal_price"), vec!["seasonal", "price", "seasonalprice"]);
    }

    #[test]
    fn exact_names_outrank_topic_words() {
        let docs = ["SOF-2367 auto-block is a 3-PR stack", "Auto blocking hours are an experiment", "unrelated note about pools"];
        let s = scaled(&docs, "SOF-2367 stack");
        assert_eq!(s[0], 1.0);
        assert!(s[1] < s[0]);
        assert_eq!(s[2], 0.0);
        assert_eq!(scaled(&docs, "zzz"), vec![0.0; 3]);
    }
}
