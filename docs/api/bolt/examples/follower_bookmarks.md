# Example: Read a native follower after a write

Start a writer and follower on the same native directory. Run the first
command in one terminal and the second after the writer has started.
Use authentication for deployments; this example binds to loopback.

```sh
relate serve --database ./bookmark-demo --bolt 7687 --auth none
RELATE_BOLT_BOOKMARK_TIMEOUT_MS=2000 relate serve \
  --database ./bookmark-demo --bolt 7688 --read-only=live --auth none
```

1. Connect directly to the writer. Send auto-commit
   `RUN "CREATE (:After {n: 42})"`, then `PULL {n: -1}`. Save the
   `bookmark` string from the final SUCCESS.
2. Connect directly to the follower. Send auto-commit
   `RUN "MATCH (n:After) RETURN n.n"` with empty parameters and
   `{bookmarks: [<saved bookmark>]}` as the extra map. After RUN
   SUCCESS, send `PULL {n: -1}`. The result contains `42`.
3. Send the read with a sequence that the fixture writer cannot reach.
   Expect RUN FAILURE `Neo.TransientError.Transaction.BookmarkTimeout`
   and no records. Send RESET before the next request.

The automated example opens a writer and native follower, sends a RUN
before the writer commits, and uses a real loopback Bolt connection:

```sh
cargo test -p relate-bolt --lib follower_bookmark_tests
```

Only reuse a token on the same store history. The token is a sequence
number; it cannot identify another store or distinguish a divergent
history. See the [bookmark contract](../spec.md#bookmarks-adr-0310).
