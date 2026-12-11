//! A bounded query-local overlay for one exact term on a dirty node corpus.

use relate_core::Result;

use super::analyzer::Analyzer;
use super::query::{Clause, Occur, Target};
use super::scoring::{bm25_idf, bm25_score};
use crate::exec::candidates::TopWindow;
use crate::fulltext_corpus::FulltextCorpusKey;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;

struct ChangedPosting {
    doc: u32,
    len: usize,
    tf: usize,
}

/// Return false before inserting anything when the old corpus plus the
/// bounded property edits cannot establish an exact answer.
pub(super) fn try_rank(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    clauses: &[Clause],
    window: &mut TopWindow,
) -> Result<bool> {
    let [Clause {
        occur: Occur::Should,
        property: None,
        target: Target::Term(term),
        boost,
    }] = clauses
    else {
        return Ok(false);
    };
    if *boost != 1.0
        || !window.fits_reserved_capacity()
        || detail.relationship
        || detail.labels.len() != 1
        || detail.properties.len() != 1
        || !graph.has_no_pending_writes()
    {
        return Ok(false);
    }

    let key = FulltextCorpusKey::from_detail(detail, index);
    let Some((corpus, edited)) = graph
        .base()
        .fulltext_property_delta(&key, graph.snapshot_ts())
    else {
        return Ok(false);
    };
    let [field] = corpus.fields.as_slice() else {
        return Ok(false);
    };
    let stat = &field.stats;
    let postings = stat.postings.get(term);
    let mut docs = stat.docs;
    let mut total_len = stat.total_len;
    let mut df = postings.map_or(0, |list| list.df());
    let mut changes = Vec::with_capacity(edited.len());
    for id in edited {
        let Ok(slot) = corpus.docs.binary_search(&id) else {
            return Ok(false);
        };
        let doc = u32::try_from(slot).expect("a corpus holds at most u32::MAX documents");
        graph.cancel_tick()?;
        let tokens = graph
            .node_prop(id, &field.property)
            .map_or_else(Vec::new, |value| index.value_positioned_tokens(&value));
        let len = tokens.len();
        let tf = tokens.iter().filter(|token| token.term == *term).count();
        let old_len = stat.lengths[slot] as usize;
        let old_match = postings.is_some_and(|list| {
            list.postings()
                .binary_search_by_key(&doc, |posting| posting.doc)
                .is_ok()
        });
        docs = docs - usize::from(old_len != 0) + usize::from(len != 0);
        total_len = total_len - old_len + len;
        df = df - usize::from(old_match) + usize::from(tf != 0);
        changes.push(ChangedPosting { doc, len, tf });
    }
    if df == 0 {
        return Ok(true);
    }

    super::note_docs_scored(df);
    let avgdl = total_len as f64 / docs as f64;
    let idf = bm25_idf(docs as f64, df as f64);
    changes.sort_unstable_by_key(|entry| entry.doc);
    let mut pending = changes.iter().peekable();
    if let Some(postings) = postings {
        for (doc, tf) in postings.doc_tf_iter() {
            graph.cancel_tick()?;
            while pending.peek().is_some_and(|entry| entry.doc < doc) {
                pending.next();
            }
            if pending.peek().is_some_and(|entry| entry.doc == doc) {
                continue;
            }
            let score = bm25_score(1.0, idf, f64::from(tf), stat.doc_len(doc), avgdl);
            window.push(score, corpus.docs[doc as usize]);
        }
    }
    for entry in changes.into_iter().filter(|entry| entry.tf != 0) {
        let score = bm25_score(1.0, idf, entry.tf as f64, entry.len as f64, avgdl);
        window.push(score, corpus.docs[entry.doc as usize]);
    }
    Ok(true)
}
