use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use relate::test_opts::{following, writable};
use relate::Database;

use crate::packstream::Pack;
use crate::protocol::{ConnConfig, FollowerBookmarks};
use crate::requests::Message;
use crate::testutil::{
    assert_closes, assert_ignored, connected_client_with, drain_all, failure_map, field, map,
    read_msg, send_reset, send_run, send_run_with, send_struct, success_map,
};

const READ: &str = "MATCH (n:After) RETURN n.n";
const FUTURE: &str = "relate:1000000";

struct Native {
    writer: Database,
    follower: Arc<Database>,
    first: String,
    dir: tempfile::TempDir,
}

impl Native {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap();
        let writer = Database::open_with(uri, writable()).unwrap();
        let first = writer
            .connect()
            .unwrap()
            .query("CREATE (:Seed)")
            .unwrap()
            .bookmark
            .unwrap();
        writer.checkpoint().unwrap();
        let follower = Arc::new(Database::open_with(uri, following()).unwrap());
        Self {
            writer,
            follower,
            first,
            dir,
        }
    }
}

fn policy(ms: u64) -> ConnConfig {
    ConnConfig {
        follower_bookmarks: FollowerBookmarks::from_millis(ms).unwrap(),
        ..ConnConfig::default()
    }
}

fn list(tokens: &[&str]) -> Pack {
    Pack::List(
        tokens
            .iter()
            .map(|token| Pack::String((*token).into()))
            .collect(),
    )
}

fn assert_pending(client: &TcpStream) {
    client
        .set_read_timeout(Some(Duration::from_millis(120)))
        .unwrap();
    let err = client
        .peek(&mut [0])
        .expect_err("RUN returned before bookmark was applied");
    assert!(crate::protocol::is_timeout(&err), "{err}");
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
}

fn rows(client: &mut TcpStream) -> Vec<Vec<Pack>> {
    success_map(read_msg(client));
    let (rows, ending) = drain_all(client, Message::Pull);
    assert!(ending.get("bookmark").is_none(), "{ending:?}");
    rows
}

#[test]
fn follower_bookmark_waits_for_the_applied_row_before_run_success() {
    let store = Native::new();
    let mut client = connected_client_with(Arc::clone(&store.follower), policy(3000));
    send_run(&mut client, READ);
    assert!(rows(&mut client).is_empty());
    // Send the next sequence before committing it, then verify the writer
    // actually issued that same bookmark. The seed's WAL byte LSN is already
    // larger than the next sequence; waiting on the wrong counter fails here.
    let next = relate::bookmark_sequence(&store.first).unwrap() + 1;
    let expected = format!("relate:{next}");
    send_run_with(
        &mut client,
        READ,
        vec![("bookmarks", list(&[&expected, &store.first]))],
    );
    assert_pending(&client);
    let issued = store
        .writer
        .connect()
        .unwrap()
        .query("CREATE (:After {n: 42})")
        .unwrap()
        .bookmark
        .unwrap();
    assert_eq!(issued, expected);
    assert_eq!(rows(&mut client), [vec![Pack::Int(42)]]);

    send_run_with(&mut client, READ, vec![("bookmarks", list(&[&issued]))]);
    assert_eq!(rows(&mut client), [vec![Pack::Int(42)]]);
}

#[test]
fn follower_bookmark_deadlines_fail_run_and_reset_recovers() {
    let store = Native::new();
    for (configured, requested) in [(150, 0), (3000, 150)] {
        let mut client = connected_client_with(Arc::clone(&store.follower), policy(configured));
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let started = Instant::now();
        send_run_with(
            &mut client,
            READ,
            vec![
                ("bookmarks", list(&[FUTURE])),
                ("tx_timeout", Pack::Int(requested)),
            ],
        );
        let failure = failure_map(read_msg(&mut client));
        assert_eq!(
            field(&failure, "code"),
            "Neo.TransientError.Transaction.BookmarkTimeout"
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(
            field(&failure, "message"),
            "follower did not apply bookmark within 150 ms"
        );
        send_struct(
            &mut client,
            Message::Pull.signature(),
            vec![map(vec![("n", Pack::Int(-1))])],
        );
        assert_ignored(&mut client, "deadline entered the failed state");
        send_reset(&mut client);
        success_map(read_msg(&mut client));

        send_run(&mut client, "RETURN 7");
        assert_eq!(rows(&mut client), [vec![Pack::Int(7)]]);
        send_run_with(&mut client, "RETURN 8", vec![("bookmarks", list(&[]))]);
        assert_eq!(rows(&mut client), [vec![Pack::Int(8)]]);
    }
}

#[test]
fn follower_bookmark_rejects_malformed_tokens_only_on_eligible_runs() {
    let store = Native::new();
    let mut client = connected_client_with(Arc::clone(&store.follower), policy(1000));
    for malformed in [
        Pack::Null,
        Pack::List(vec![Pack::Int(1)]),
        list(&["neo4j:1"]),
        list(&["relate:0"]),
        list(&["relate:01"]),
        list(&["relate:+1"]),
        list(&["relate:18446744073709551615"]),
        list(&["relate:18446744073709551616"]),
        list(&[&store.first, "wrong"]),
    ] {
        send_run_with(&mut client, READ, vec![("bookmarks", malformed)]);
        let failure = failure_map(read_msg(&mut client));
        assert_eq!(
            field(&failure, "code"),
            "Neo.ClientError.Transaction.InvalidBookmark"
        );
        send_reset(&mut client);
        success_map(read_msg(&mut client));
    }

    send_struct(
        &mut client,
        Message::Begin.signature(),
        vec![map(vec![("bookmarks", list(&[FUTURE]))])],
    );
    success_map(read_msg(&mut client));
    send_run_with(&mut client, "RETURN 9", vec![("bookmarks", Pack::Null)]);
    assert_eq!(rows(&mut client), [vec![Pack::Int(9)]]);
    send_struct(&mut client, Message::Rollback.signature(), vec![]);
    success_map(read_msg(&mut client));

    for mut client in [
        connected_client_with(Arc::clone(&store.follower), ConnConfig::default()),
        connected_client_with(Arc::new(store.writer), policy(1000)),
    ] {
        send_run_with(&mut client, "RETURN 10", vec![("bookmarks", Pack::Null)]);
        assert_eq!(rows(&mut client), [vec![Pack::Int(10)]]);
    }
}

#[test]
fn follower_bookmark_shutdown_closes_waiting_connection() {
    let store = Native::new();
    let config = policy(20_000);
    let mut client = connected_client_with(store.follower, config.clone());
    send_run_with(&mut client, READ, vec![("bookmarks", list(&[FUTURE]))]);
    assert_pending(&client);
    config.follower_bookmarks.unwrap().shutdown();
    assert_closes(&mut client, "shutdown interrupts the wait");
}

#[test]
fn follower_bookmark_returns_follow_error_without_waiting_for_deadline() {
    let store = Native::new();
    let mut client = connected_client_with(Arc::clone(&store.follower), policy(20_000));
    send_run_with(&mut client, READ, vec![("bookmarks", list(&[FUTURE]))]);
    assert_pending(&client);

    // A bad published envelope fails the next native follow poll.
    let manifest = store.dir.path().join("manifest.json");
    assert!(manifest.is_file());
    std::fs::write(manifest, b"not a manifest").unwrap();
    let failure = failure_map(read_msg(&mut client));
    assert_eq!(
        field(&failure, "code"),
        "Neo.DatabaseError.General.UnknownError"
    );
}
