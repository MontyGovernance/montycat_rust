use montycat::Engine;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[derive(Default)]
struct State {
    files: HashMap<String, String>,
    uploads: HashMap<String, String>,
    requests: Vec<Vec<String>>,
}

/// A stand-in engine answering the transfer commands from memory.
async fn fake_engine(text: &'static str) -> (Engine, Arc<Mutex<State>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(State::default()));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let raw: Vec<String> = serde_json::from_value(request["raw"].clone()).unwrap();
                    let reply = answer(&mut state.lock().unwrap(), raw, text);
                    write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });
        }
    });
    let engine = Engine::new(
        "127.0.0.1".into(),
        port,
        "root".into(),
        "secret".into(),
        Some("shop".into()),
        false,
    );
    (engine, state)
}

fn answer(state: &mut State, raw: Vec<String>, text: &str) -> Value {
    state.requests.push(raw.clone());
    let ok = |payload: Value| json!({ "status": true, "payload": payload, "error": null });
    match raw[0].as_str() {
        "export" => {
            state.files.insert("s.k.1.mcx".into(), text.into());
            ok(
                json!({ "file": "/srv/exports/s.k.1.mcx", "count": 3, "bytes": text.len(), "sha256": "abc" }),
            )
        }
        "export-download" => {
            let all = state.files[&raw[2]].clone();
            let offset: usize = raw[4].parse().unwrap();
            let end = all[offset..]
                .find('\n')
                .map(|i| offset + i + 1)
                .unwrap_or(all.len());
            ok(
                json!({ "data": &all[offset..end], "next": end, "done": end >= all.len(), "size": all.len() }),
            )
        }
        "export-upload" => {
            let current = state.uploads.entry(raw[2].clone()).or_default();
            assert_eq!(raw[4].parse::<usize>().unwrap(), current.len());
            current.push_str(&raw[6]);
            let size = current.len();
            let last = raw.get(7).map(String::as_str) == Some("final");
            if last {
                let text = state.uploads.remove(&raw[2]).unwrap();
                state.files.insert(raw[2].clone(), text);
            }
            ok(json!({ "size": size, "done": last }))
        }
        "import" => {
            let name = &raw[raw.iter().position(|token| token == "file").unwrap() + 1];
            ok(json!({ "import": "done", "count": 3, "file": state.files.get(name) }))
        }
        "export-remove" => ok(json!({ "removed": state.files.remove(&raw[2]).is_some() })),
        other => panic!("unexpected {other}"),
    }
}

fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "montycat-rust-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn export_keyspace_downloads_to_a_private_file_and_removes_the_server_copy() {
    let (engine, state) = fake_engine("header\nrecord\nend\n").await;
    let target = temp_dir().join("docs.mcx");
    let reply: Value = serde_json::from_slice(
        &engine
            .export_keyspace("docs", &target, false, None)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["status"], true);
    assert_eq!(reply["payload"]["saved_to"], target.display().to_string());
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "header\nrecord\nend\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    {
        let state_now = state.lock().unwrap();
        assert_eq!(
            state_now.requests[0],
            ["export", "store", "shop", "keyspace", "docs"]
        );
        assert_eq!(
            state_now
                .requests
                .iter()
                .filter(|r| r[0] == "export-download")
                .count(),
            3
        );
        assert_eq!(state_now.requests.last().unwrap()[0], "export-remove");
        assert!(state_now.files.is_empty());
    }

    let again: Value = serde_json::from_slice(
        &engine
            .export_keyspace("docs", &target, false, None)
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(again["status"], false);
    assert!(again["error"].as_str().unwrap().contains("already exists"));
}

#[tokio::test]
async fn import_keyspace_uploads_in_order_imports_and_removes_the_server_copy() {
    let (engine, state) = fake_engine("").await;
    let source = temp_dir().join("in.mcx");
    std::fs::write(&source, "header\nrecord\nend\n").unwrap();
    let reply: Value = serde_json::from_slice(
        &engine
            .import_keyspace("docs", &source, true, Some("other"))
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply["status"], true);
    assert_eq!(reply["payload"]["file"], "header\nrecord\nend\n");
    let state = state.lock().unwrap();
    let import = state.requests.iter().find(|r| r[0] == "import").unwrap();
    assert_eq!(
        &import[..6],
        ["import", "store", "other", "keyspace", "docs", "file"]
    );
    assert!(import[6].starts_with("upload."));
    assert_eq!(import[7], "allow-dangling");
    assert_eq!(state.requests.last().unwrap()[0], "export-remove");
    assert!(state.files.is_empty());
}

#[tokio::test]
async fn store_calls_omit_the_keyspace() {
    let (engine, state) = fake_engine("header\nrecord\nend\n").await;
    let target = temp_dir().join("shop.mcx");
    engine.export_store(&target, false, None).await.unwrap();
    engine
        .import_store(&target, false, Some("copy"))
        .await
        .unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.requests[0], ["export", "store", "shop"]);
    let import = state.requests.iter().find(|r| r[0] == "import").unwrap();
    assert_eq!(&import[..4], ["import", "store", "copy", "file"]);
}
