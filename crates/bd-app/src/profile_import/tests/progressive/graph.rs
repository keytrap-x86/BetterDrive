//! Exercise the real bridge, guarded file write, upload session, provider
//! database, ranged reads, and recovery across a fresh bridge instance.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use super::*;

const SIZE: usize = 10 * 1024 * 1024 + 57;

fn seed(f: &Fixture, docs: &RemoteItem) {
    use bd_model::{AccountKind, RemoteChange};
    let mut store = bd_store::Store::open(&f.data.join("state.db")).unwrap();
    let acct = store
        .upsert_account(AccountKind::Personal, None, "example@example.invalid")
        .unwrap();
    let drive = store.upsert_drive(acct, "drive").unwrap();
    let root = RemoteItem {
        id: "root".into(),
        parent_id: None,
        name: "root".into(),
        ..docs.clone()
    };
    store
        .apply_delta_page(
            drive,
            &[RemoteChange::Upsert(root), RemoteChange::Upsert(docs.clone())],
            None,
            Some("done"),
        )
        .unwrap();
    let token = json!({"client_id":"test","access_token":"fixture","refresh_token":"fixture",
        "scopes":bd_auth::DEFAULT_SCOPES,"access_expires_at":4_000_000_000u64});
    fs::write(f.data.join("token.json"), token.to_string()).unwrap();
}

type HttpRequest = (String, String, HashMap<String, String>, Vec<u8>);

fn request(s: &TcpStream) -> Option<HttpRequest> {
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap() == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap().to_string();
    let path = parts.next().unwrap().to_string();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" {
            break;
        }
        let (key, value) = h.split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let len = headers.get("content-length").map_or(0, |s| s.parse().unwrap());
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    Some((method, path, headers, body))
}

#[test]
fn two_upload_chunks_and_three_checked_ranges_repeat_only_verification_after_a_bad_last_byte() {
    let f = Fixture::new();
    f.replies.lock().unwrap()["account"]["quotaTotal"] = json!(100_000_000);
    let source = f.home.join("Documents/movie");
    let payload: Vec<_> = (0..SIZE).map(|i| (i % 251) as u8).collect();
    fs::write(&source, &payload).unwrap();
    let (record, cloud) = prepare(&f);
    seed(&f, &cloud.root);

    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let corrupt = Arc::new(AtomicBool::new(true));
    let bad = corrupt.clone();
    let docs = record.remote_id.clone();
    let server = std::thread::spawn(move || {
        let mut sessions = 0;
        let mut puts = 0;
        let mut ranges = 0;
        let mut uploaded = Vec::new();
        for sock in socket.incoming() {
            let mut s = sock.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
            let Some((method, path, headers, body)) = request(&s) else {
                break;
            };
            let doc =
                json!({"id":docs,"name":"Documents","eTag":"doc-tag","folder":{},"parentReference":{"id":"root"}});
            // Graph may omit file.hashes. The writer still has its locally computed hash.
            let file =
                json!({"id":"movieid","name":"movie","file":{},"size":SIZE,"eTag":"v1","parentReference":{"id":docs}});
            let mut status = "200 OK";
            let mut extra = String::new();
            if path != "/session" {
                assert_eq!(headers["authorization"], "Bearer fixture");
            }
            let bytes = if path.starts_with("/me/drive?") {
                json!({"id":"drive","driveType":"personal"}).to_string().into_bytes()
            } else if path.starts_with("/me/drive/root?") {
                json!({"id":"root","name":"root","folder":{},"root":{}})
                    .to_string()
                    .into_bytes()
            } else if path.contains("/children?") {
                if uploaded.len() == SIZE {
                    json!({"value":[&file]}).to_string().into_bytes()
                } else {
                    json!({"value":[]}).to_string().into_bytes()
                }
            } else if path.ends_with(":/movie:/createUploadSession") {
                assert_eq!(method, "POST");
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["item"]["@microsoft.graph.conflictBehavior"],
                    "fail"
                );
                sessions += 1;
                json!({"uploadUrl":format!("http://{addr}/session")})
                    .to_string()
                    .into_bytes()
            } else if path == "/session" {
                assert_eq!(method, "PUT");
                assert!(!headers.contains_key("authorization"));
                assert_eq!(
                    headers["content-range"],
                    format!("bytes {}-{}/{}", uploaded.len(), uploaded.len() + body.len() - 1, SIZE)
                );
                uploaded.extend(body);
                puts += 1;
                if uploaded.len() < SIZE {
                    status = "202 Accepted";
                    json!({"nextExpectedRanges":[format!("{}-",uploaded.len())]})
                        .to_string()
                        .into_bytes()
                } else {
                    assert_eq!(uploaded, payload);
                    status = "201 Created";
                    file.to_string().into_bytes()
                }
            } else if path == "/me/drive/items/movieid/content" {
                assert_eq!(method, "GET");
                assert_eq!(headers["if-match"], "v1");
                assert_eq!(uploaded.len(), SIZE);
                let (from, to) = headers["range"]
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let (from, to) = (from.parse::<usize>().unwrap(), to.parse::<usize>().unwrap());
                assert!(to - from < 4 * 1024 * 1024);
                ranges += 1;
                status = "206 Partial Content";
                extra = format!("Content-Range: bytes {from}-{to}/{SIZE}\r\n");
                let mut bytes = uploaded[from..=to].to_vec();
                if to + 1 == SIZE && bad.load(Ordering::Acquire) {
                    *bytes.last_mut().unwrap() ^= 1;
                }
                bytes
            } else if path.starts_with("/me/drive/items/movieid?") {
                file.to_string().into_bytes()
            } else if path.starts_with("/me/drive/items/id%2DDocuments?") {
                doc.to_string().into_bytes()
            } else {
                panic!("unexpected {method} {path}")
            };
            write!(
                s,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n",
                bytes.len()
            )
            .unwrap();
            s.write_all(&bytes).unwrap();
        }
        (sessions, puts, ranges)
    });
    let run = || {
        let policy = bd_auth::policy::EnterprisePolicy {
            graph_base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let bridge = bd_ffi::Bridge::open_with_policy(&f.data, policy).unwrap();
        Job {
            engine: &bridge,
            ..f.job()
        }
        .check_moves()
        .unwrap()
        .remove(0)
    };
    let pending = run();
    assert!(pending.waiting.is_some());
    assert_eq!(source.metadata().unwrap().len(), SIZE as u64);
    assert_eq!(f.live_path(Folder::Documents), record.original);
    corrupt.store(false, Ordering::Release);
    let done = run();
    drop(TcpStream::connect(addr).unwrap());
    assert_eq!(server.join().unwrap(), (1, 2, 6));
    assert_eq!(done.waiting, None);
    assert_eq!(done.record.movement, MoveState::Complete { leftovers: false });
    assert!(!source.exists());
    assert_eq!(f.live_path(Folder::Documents), record.target);
}

#[test]
fn stop_interrupts_an_in_flight_graph_read_without_waiting_for_a_response() {
    use bd_ffi::known_folders::online::CancelToken;

    let (f, record, cloud) = single();
    seed(&f, &cloud.root);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let policy = bd_auth::policy::EnterprisePolicy {
        graph_base_url: format!("http://{}", listener.local_addr().unwrap()),
        ..Default::default()
    };
    let bridge = bd_ffi::Bridge::open_with_policy(&f.data, policy).unwrap();
    let token = CancelToken::new();
    let request_stop = token.clone();
    let (stopped, done) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (_, path, _, _) = request(&client).unwrap();
        assert!(path.starts_with("/me/drive?"));
        request_stop.cancel();
        if done.recv_timeout(Duration::from_secs(5)).is_err() {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            panic!("stop waited for the server");
        }
    });
    let reports = Job {
        engine: &bridge,
        ..f.job()
    }
    .check_moves_with(&token, |_| {})
    .unwrap();
    stopped.send(()).unwrap();
    server.join().unwrap();
    assert!(reports[0].waiting.is_some());
    assert_eq!(f.records(), vec![record.clone()]);
    assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(f.live_path(Folder::Documents), record.original);
}

#[test]
fn quota_refusal_keeps_the_file_and_an_unanswered_folder_creation_can_be_stopped() {
    use bd_ffi::known_folders::online::{CancelToken, Online};

    let (f, record, cloud) = single();
    seed(&f, &cloud.root);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let policy = bd_auth::policy::EnterprisePolicy {
        graph_base_url: format!("http://{}", listener.local_addr().unwrap()),
        ..Default::default()
    };
    let bridge = bd_ffi::Bridge::open_with_policy(&f.data, policy).unwrap();
    let token = CancelToken::new();
    let request_stop = token.clone();
    let (stopped, done) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (method, path, _, data) = request(&client).unwrap();
        let response = r#"{"error":{"code":"quotaLimitReached","message":"full"}}"#;
        write!(
            client,
            "HTTP/1.1 507 Insufficient Storage\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
        drop(client);
        assert_eq!(method, "PUT");
        assert!(path.ends_with("/content?@microsoft.graph.conflictBehavior=fail"));
        assert_eq!(data, b"alpha");
        let (mut client, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (method, path, _, body) = request(&client).unwrap();
        request_stop.cancel();
        if done.recv_timeout(Duration::from_secs(5)).is_err() {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            panic!("stop waited for folder creation");
        }
        assert_eq!(method, "POST");
        assert!(path.ends_with("/children"));
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap()["@microsoft.graph.conflictBehavior"],
            "fail"
        );
    });
    let remote = Online::new(&bridge, &token).unwrap();
    let source = record.original.join("a.txt");
    let send = |name, path| remote.create_new(&record.remote_id, name, path, &f.cancel, &|_, _| {});
    assert_eq!(send("a.txt", Some(source.as_path())), Err(UploadFailure::Quota));
    assert_eq!(send("folder", None), Err(UploadFailure::Unavailable));
    stopped.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(fs::read(source).unwrap(), b"alpha");
    assert_eq!(f.live_path(Folder::Documents), record.original);
}
