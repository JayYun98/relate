# Rust: native embedding

## Install

Depend on the `relate` crate in `Cargo.toml`. To use a source checkout,
point the dependency at `relate/relate` inside the repository.

## Minimal usage

Open an existing native directory in `OpenMode::Follow`. Save the polled
revision after the refresh succeeds.

```rust
use relate::{Database, FollowerRevision, OpenMode, OpenOptions};

let db = Database::open_with(
    "./mydata",
    OpenOptions { mode: OpenMode::Follow, ..OpenOptions::default() },
)?;

fn refresh(db: &Database, last: &mut Option<FollowerRevision>) -> relate::Result<()> {
    let revision = db.follower_revision()?;
    if revision != *last {
        let rows = db.connect()?.query("MATCH (n:Item) RETURN n.title")?;
        println!("{:?}", rows.rows);
        *last = revision;
    }
    Ok(())
}

let mut last = None;
refresh(&db, &mut last)?;
```

## Gotchas

- `follower_revision()` returns `None` for other open modes. Promotion of a
  Follow handle keeps the token available, including for its own writes.
- A revision can cover several commits. Compare only on the same open
  handle, and reset `last` when you reopen. A revision is not a bookmark.
- A new query chooses its own view. A pinned transaction keeps its existing
  view after the revision changes.
- Polling can return the same health errors as a new read. With
  `FollowGapPolicy::Yield`, retryable `follow-gap` requires reopening.

Full contract: `docs/api/rust/spec.md`.
Runnable example: `cargo run -p relate --example follower_revision`.
