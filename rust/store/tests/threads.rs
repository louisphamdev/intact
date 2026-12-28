use std::collections::BTreeMap;

use intact_store::{PendingLogin, Store};

#[tokio::test]
async fn the_two_threads_of_the_store_do_not_lose_or_repeat_a_write() {
    let path = std::env::temp_dir().join(format!("intact-store-threads-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path.to_string_lossy()).unwrap();
    let id = store.run(|db| db.create_connection("p", "l", "s")).await.unwrap().id;
    let login = PendingLogin { state: "st".into(), provider: "p".into(), verifier: "v".into(), ..PendingLogin::default() };
    store.run(move |db| db.put_pending_login(&login)).await.unwrap();

    // Each job starts on its thread before the test waits for any, so the two connections write at once.
    for i in 0..20 {
        let (id, values) = (id.clone(), BTreeMap::from([(format!("k{i}"), "v".to_owned())]));
        let job = move |db: &mut intact_store::Db| db.set_meta(&id, &values).unwrap();
        if i % 2 == 0 { store.start(job) } else { store.start_slow(job) }
    }
    let (first, second) = tokio::join!(store.run(|db| db.take_pending_login("st")), store.run_slow(|db| db.take_pending_login("st")));
    assert_eq!(usize::from(first.is_some()) + usize::from(second.is_some()), 1);
    store.run_slow(|_| ()).await;
    let connections = store.run(|db| db.list_connections()).await.unwrap();
    assert_eq!(connections[0].meta.len(), 20);
    drop(store);
    // The threads close the file a moment after the drop, and Windows does not remove an open file.
    let _ = std::fs::remove_file(&path);
}
