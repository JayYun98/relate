# Why did this full-text hit rank higher?

Local feature proposal for outside contribution. No upstream decision or
ADR number is implied. AI assisted with this proposal, code and tests.
A human should reproduce and review the change before sharing an issue.

With two documents whose title and body are swapped, searching for
`title:relate^2 OR body:relate` returns two scores in a 2:1 ratio.
Neither the total nor PROFILE tells a search agent which field contributed.
Re-querying each field separately loses the original clause identities
and cannot expose the term frequencies.

Use a read-only CALL with a bound node, one index and one query. Return
one row per matching analyzed clause and field, repeating the final score.
Limit this first version to exact optional leaves at the root. Reject other
analyzed shapes before looking for the node, so a missing hit cannot mask
unsupported scoring. A node outside the current index population and a
non-match both produce no rows. Read only the current graph's corpus;
never score text supplied by the caller.

Reuse the index analyzer, compiler, BM25 kernel, document fold and boolean
evaluation. Seek the selected id in the sorted node population and its
ordinal in each matching posting list. A cold corpus still costs a full
build. Keep diagnostics out of the normal ranking loop and cursor layout.
The boost applies after adding fields, so summing boosted field values
can round differently. The fold's final score is authoritative.

The procedure name and columns are proposals for maintainer review.
Relationship indexes, analyzer overrides, rank windows, filters, hybrid
scores and explanations of non-matches are outside this experiment.
