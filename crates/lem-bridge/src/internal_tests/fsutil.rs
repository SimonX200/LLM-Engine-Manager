//! T4 W2 drill: `fsutil::atomic_write` under concurrent writers + a tight reader loop.
//! The OLD truncate-then-write exposed empty/partial documents to readers; the tmp+rename
//! helper must never. `use super::*` resolves against `fsutil.rs` (the owner).
use super::atomic_write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[test]
fn atomic_write_never_exposes_a_partial_status_document() {
    let tmp = crate::test_fixtures::TempDir::new("atomic-status");
    let path = tmp.path().join("status.json");
    // seed a baseline document so the reader has something to race against from read #1
    atomic_write(&path, br#"{"state":"starting"}"#).unwrap();

    let stop = Arc::new(AtomicUsize::new(0)); // 0 = keep reading
    let bad = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));

    // reader: EVERY read must be ENOENT (tolerated: pre-seed window only in theory) or a
    // FULLY parseable JSON document carrying a `state` field — never empty, never truncated.
    let reader = {
        let (stop, bad, reads, path) =
            (stop.clone(), bad.clone(), reads.clone(), path.clone());
        std::thread::spawn(move || {
            while stop.load(Ordering::Relaxed) == 0 {
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        reads.fetch_add(1, Ordering::Relaxed);
                        match serde_json::from_slice::<serde_json::Value>(&bytes) {
                            Ok(v) if v.get("state").is_some() => {}
                            _ => {
                                bad.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        bad.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            reads.load(Ordering::Relaxed)
        })
    };

    // 50 writer threads × 20 documents each (the review's N=50 rapid-writer shape)
    let writers: Vec<_> = (0..50u32)
        .map(|w| {
            let path = path.clone();
            std::thread::spawn(move || {
                for i in 0..20u32 {
                    let doc = format!(r#"{{"state":"ready","writer":{w},"seq":{i}}}"#);
                    atomic_write(&path, doc.as_bytes()).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(1, Ordering::Relaxed);
    let reads = reader.join().unwrap();

    assert_eq!(bad.load(Ordering::Relaxed), 0, "reader saw a torn/empty document");
    assert!(
        reads > 100,
        "the reader must actually observe the churn (got {reads} reads)"
    );
    // the final document is intact and parseable
    let final_doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(final_doc.get("state").is_some(), "{final_doc}");
    // rename consumes the temporary: no `.tmp` residue anywhere under the state root
    let residue: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp"))
        .collect();
    assert!(residue.is_empty(), "atomic_write left tmp residue: {residue:?}");
}