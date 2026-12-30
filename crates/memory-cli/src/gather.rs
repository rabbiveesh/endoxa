//! What a ranked read (recall, ask) works on. On files that is the whole store, ranked in memory. On
//! an indexed store it is the query's neighbourhood, with the similarity and keyword scores already
//! computed; scope, frontier and the final order are still decided here, by the same code.

use crate::{context, rank, Belief, Graph, Hit};
use memory_embed::{EmbedError, Embedder, PATIENT};
use memory_store::{Query, Scope, Store};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Candidates per ranking on the first try. Far more than a recall shows, so that hits lost to the
/// frontier, the duplicate fold or a boost have replacements.
const K: usize = 200;
/// How many of them to read. In a repo of 1,640 memories the 100th nearest was 8 to 18% less alike than the 8th, and
/// the confidence boost is at most 12%, so nothing that would be shown is left out.
const MOST: usize = 96;

/// Scores an indexed store computed.
pub struct Ranks {
    cosine: HashMap<String, f32>,
    bm25: HashMap<String, f32>,
    pub window: Option<(String, String)>,
}

pub struct Read {
    pub g: Graph,
    /// None = rank in memory.
    pub ranks: Option<Ranks>,
    /// Content beliefs in scope, when `g` doesn't hold them all.
    pub in_scope: Option<usize>,
}

pub struct Reader<'a> {
    dir: PathBuf,
    store: Box<dyn Store>,
    scopes: &'a [String],
    query: &'a str,
    clearance: u8,
    /// Indexed stores only: the scope filter.
    scope: Scope,
    /// The query's vector or why there is none, once asked for.
    vector: Option<Result<Vec<f32>, EmbedError>>,
    /// Spent waiting for the query's vector, and reading an indexed store.
    pub vector_time: Duration,
    pub store_time: Duration,
    /// How many of its searches went through the vector index.
    pub indexed: usize,
}

impl<'a> Reader<'a> {
    pub fn new(dir: &Path, scopes: &'a [String], query: &'a str, clearance: Option<u8>) -> Reader<'a> {
        let configured = crate::configured_clearance();
        Reader {
            dir: dir.to_path_buf(),
            store: memory_store::open(dir),
            scopes,
            query,
            clearance: clearance.map_or(configured, |c| c.min(configured)),
            scope: Scope::default(),
            vector: None,
            vector_time: Duration::ZERO,
            store_time: Duration::ZERO,
            indexed: 0,
        }
    }

    /// Get the query's vector now. A server does this before it takes the store into memory: the
    /// model is the slow part, and it needs no memory of ours.
    pub fn embed_first(&mut self) {
        if crate::backlog::on() {
            let t = Instant::now();
            self.vector = Some(crate::embed_query(self.query));
            self.vector_time += t.elapsed();
        }
    }

    fn vector(&self) -> Result<Vec<f32>, EmbedError> {
        self.vector.clone().unwrap_or_else(|| crate::embed_query(self.query))
    }

    /// The beliefs in scope that could answer the query.
    pub fn read(&mut self, limit: usize) -> Result<Read, String> {
        let t = Instant::now();
        let r = self.read_near(limit);
        self.store_time += t.elapsed();
        r
    }

    fn read_near(&mut self, limit: usize) -> Result<Read, String> {
        if !self.store.indexed() {
            return Ok(Read { g: self.store.load()?, ranks: None, in_scope: None });
        }
        self.scope = context::stored_scope(self.store.scopes()?, self.scopes);
        self.vector = Some(self.embed_missing(false).and_then(|_| self.vector()));
        let (mut k, mut most) = (K.max(limit * 8), MOST.max(limit * 8));
        loop {
            let n = self.gather(false, k, most, None)?;
            self.indexed += n.indexed as usize;
            let ranks = Ranks { cosine: n.cosine, bm25: n.bm25, window: n.window };
            // Most candidates can be out of date on a much-revised topic: look further.
            let sg = crate::scoped_view_at(&n.graph, self.scopes, context::Reach::Soft, Some(self.clearance)).graph;
            let live = sg.current_content(&sg.defeated()).iter().filter(|b| ranks.scored(&b.id)).count();
            if live >= limit * 2 || !n.cut {
                return Ok(Read { g: n.graph, ranks: Some(ranks), in_scope: Some(n.in_scope) });
            }
            k *= 4;
            most *= 4;
        }
    }

    /// The beliefs outside the scope that could answer it: from the whole store `g` when it is all
    /// in memory, else gathered the same way, unless none is nearer than `bar`.
    pub fn outside(&mut self, g: &Graph, limit: usize, bar: f32) -> Result<(Graph, Option<Ranks>), String> {
        if !self.store.indexed() {
            return Ok((Graph::from_beliefs(g.iter().cloned().collect()), None));
        }
        let t = Instant::now();
        self.embed_missing(true)?;
        let n = self.gather(true, K.max(limit * 4), MOST, Some(bar))?;
        self.store_time += t.elapsed();
        self.indexed += n.indexed as usize;
        Ok((n.graph, Some(Ranks { cosine: n.cosine, bm25: n.bm25, window: n.window })))
    }

    fn gather(&self, outside: bool, k: usize, most: usize, over: Option<f32>) -> Result<memory_store::Neighborhood, String> {
        let emb = Embedder::from_env();
        let vector = self.vector.as_ref().and_then(|v| v.as_ref().ok()).map(|v| (emb.model(), v.as_slice()));
        self.store.gather(&Query { scope: &self.scope, outside, clearance: self.clearance, text: self.query, vector, k, most, keyword: crate::keyword_share(), over })
    }

    /// Embed what this read covers and has no vector yet, as the in-memory ranking does.
    fn embed_missing(&self, outside: bool) -> Result<(), EmbedError> {
        if crate::backlog::on() {
            return Ok(()); // a job does it for each memory saved, and looking here costs every recall
        }
        let emb = Embedder::from_env();
        let db = EmbedError::Down;
        loop {
            let need = self.store.unembedded(&self.scope, outside, emb.model(), 256).map_err(db)?;
            if need.is_empty() {
                return Ok(());
            }
            let (ids, claims): (Vec<String>, Vec<String>) = need.into_iter().unzip();
            let vectors: HashMap<String, Vec<f32>> = ids.iter().cloned().zip(emb.docs(&claims, PATIENT)?).filter_map(|(id, v)| Some((id, v?))).collect();
            self.store.save_vectors(emb.model(), &vectors, &ids).map_err(db)?;
            if vectors.len() < ids.len() {
                return Ok(()); // the model won't take the rest, so they are found by their words
            }
        }
    }

    /// Best first, with each belief's plain cosine. Err = no embeddings, use `lexical`.
    pub fn rank(&mut self, ranks: Option<&Ranks>, current: &[&Belief], keyword: f32) -> Result<(Vec<Hit>, HashMap<String, f32>), EmbedError> {
        let Some(r) = ranks else {
            let mut asked = self.vector.take();
            let out = rank(&self.dir, current, self.query, keyword, || asked.get_or_insert_with(|| crate::embed_query(self.query)).clone());
            self.vector = asked;
            return out;
        };
        if let Some(Err(e)) = &self.vector {
            return Err(e.clone());
        }
        let raw: HashMap<String, f32> = current.iter().filter_map(|b| Some((b.id.clone(), *r.cosine.get(&b.id)?))).collect();
        let best = current.iter().filter_map(|b| r.bm25.get(&b.id)).copied().fold(0.0, f32::max);
        let words = |i: usize| if best > 0.0 { r.bm25.get(&current[i].id).copied().unwrap_or(0.0) / best } else { 0.0 };
        // A neighbour of the candidates that isn't one itself has neither score, and stays out.
        Ok((crate::blend(current, &raw, words, keyword), raw))
    }
}

impl Ranks {
    fn scored(&self, id: &str) -> bool {
        self.cosine.contains_key(id) || self.bm25.contains_key(id)
    }
}

/// Keyword-only ranking, for when there are no embeddings.
pub fn lexical(ranks: Option<&Ranks>, current: &[&Belief], query: &str) -> Vec<Hit> {
    let Some(r) = ranks else { return crate::lexical(current, query) };
    let mut hits: Vec<(f32, &Belief)> = current.iter().filter_map(|b| r.bm25.get(&b.id).map(|s| (*s, *b))).collect();
    hits.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.1.slug.cmp(&b.1.slug)));
    hits.into_iter().map(|(_, b)| (b.id.clone(), b.slug.clone(), b.claim.clone(), None)).collect()
}
