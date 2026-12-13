use std::thread;
use std::time::{Duration, Instant};

use relate::{Database, OpenMode, OpenOptions, Value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("db");
    let uri = path.to_str().expect("UTF-8 store path");
    let writer = Database::open(uri)?;
    let mut write = writer.connect()?;
    write.execute("CREATE (:Item {title: 'before'})")?;
    writer.checkpoint()?;

    let follower = Database::open_with(
        uri,
        OpenOptions {
            mode: OpenMode::Follow,
            ..OpenOptions::default()
        },
    )?;
    let mut read = follower.connect()?;
    let query = "MATCH (n:Item) RETURN n.title";
    let before = follower.follower_revision()?.expect("Follow open");
    assert_eq!(
        read.query(query)?.rows[0][0],
        Value::String("before".into())
    );

    write.execute("MATCH (n:Item) SET n.title = 'after'")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while follower.follower_revision()? == Some(before) {
        assert!(Instant::now() < deadline, "follower did not catch up");
        thread::sleep(Duration::from_millis(20));
    }

    let result = read.query(query)?;
    assert_eq!(result.rows[0][0], Value::String("after".into()));
    println!("Follower view refreshed: after");
    Ok(())
}
