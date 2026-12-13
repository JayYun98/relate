# Poll a follower's published view

From the repository root, run:

```sh
cargo run -p relate --example follower_revision
```

The [example source](../../../../relate/relate/examples/follower_revision.rs)
opens a writer and a native follower on one temporary directory. It records
the follower's revision and reads an item's title. After the writer updates
the title, it polls the revision and reruns the query once the revision
changes. Expect `Follower view refreshed: after`.

Use the same open follower handle for both polls. Run the refresh outside
a pinned transaction so the query can see the new view. The poll can
return the same health errors as a new read. With `FollowGapPolicy::Yield`,
a retryable `follow-gap` means you must reopen the handle before polling
again.
