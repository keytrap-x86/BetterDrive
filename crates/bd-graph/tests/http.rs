//! The Graph client against a local fake HTTP server: checks the requests
//! sent (paths, headers, chunks) and how responses are mapped.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bd_auth::StaticToken;
use bd_graph::{DeltaSource, DownloadExpectation, GraphClient, GraphError, RemoteDrive};
use bd_model::RemoteChange;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use wiremock::matchers::{body_bytes, body_json, header, method, path, query_param};
use wiremock::{Match, Mock, MockServer, Request, Respond, ResponseTemplate};

/// Each test has its own Tokio runtime, but Graph clients share a connection
/// pool. Reusing Wiremock's port can pick up a socket owned by a runtime
/// that is shutting down and spuriously retry a PUT or a range request.
async fn mock_server() -> MockServer {
    MockServer::builder().start().await
}

fn client(server: &MockServer) -> GraphClient {
    GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &server.uri())
        .unwrap()
        .with_retry_backoff(Duration::from_millis(1))
}

fn item_json(id: &str, name: &str, etag: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": name, "size": 5, "eTag": etag, "cTag": "c",
        "parentReference": {"id": "PARENT"},
        "file": {"hashes": {"quickXorHash": "HASH"}}
    })
}

#[tokio::test]
async fn delta_follows_links_and_sends_the_token() {
    let server = mock_server().await;
    let next = format!("{}/suite", server.uri());
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{"id": "R", "name": "root", "root": {}, "folder": {}}],
            "@odata.nextLink": next,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/suite"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{"id": "X", "deleted": {}}],
            "@odata.deltaLink": "fin",
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut c = client(&server);
    let first = c.delta_page(None).await.unwrap();
    assert_eq!(first.changes.len(), 1);
    let second = c.delta_page(first.next_link.as_deref()).await.unwrap();
    assert_eq!(second.changes, vec![RemoteChange::Deleted { id: "X".into() }]);
    assert_eq!(second.delta_link.as_deref(), Some("fin"));
}

#[tokio::test]
async fn throttling_is_retried_after_the_requested_delay() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(2)
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root/delta"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"value": [], "@odata.deltaLink": "d"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let page = client(&server).delta_page(None).await.unwrap();
    assert_eq!(page.delta_link.as_deref(), Some("d"));
}

#[tokio::test]
async fn expired_delta_token_is_reported() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(410))
        .mount(&server)
        .await;
    let err = client(&server)
        .delta_page(Some(&format!("{}/vieux", server.uri())))
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::DeltaTokenExpired));
}

#[tokio::test]
async fn download_follows_the_redirect_and_writes_the_file() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/A%211/content"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/blob", server.uri())))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/blob"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7u8; 300_000]))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f.bin");
    client(&server)
        .download("A!1", &dest, &DownloadExpectation::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 300_000]);
}

#[tokio::test]
async fn download_handles_empty_file_and_multi_mib_payload() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/EMPTY/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(Vec::<u8>::new()))
        .expect(1)
        .mount(&server)
        .await;

    // 3 MiB + 12,345 bytes: exceeds the 256 KiB BufWriter capacity and leaves
    // an unaligned tail that must be flushed before returning.
    let large_len = 3 * 1024 * 1024 + 12_345;
    let large_payload: Vec<u8> = (0..large_len).map(|i| ((i * 31 + 17) % 251) as u8).collect();
    Mock::given(method("GET"))
        .and(path("/me/drive/items/LARGE/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(large_payload.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let mut c = client(&server);

    let empty_dest = dir.path().join("empty.bin");
    c.download("EMPTY", &empty_dest, &DownloadExpectation::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&empty_dest).unwrap(), Vec::<u8>::new());

    let large_dest = dir.path().join("large.bin");
    c.download("LARGE", &large_dest, &DownloadExpectation::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&large_dest).unwrap(), large_payload);
}

#[tokio::test]
async fn download_removes_partial_file_before_retrying_interrupted_stream() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("retried.bin");
    let dest_for_server = dest.clone();

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_server = Arc::clone(&attempts);
    let partial_removed_before_retry = Arc::new(AtomicBool::new(false));
    let removed_for_server = Arc::clone(&partial_removed_before_retry);

    let final_body = b"recovered-complete-payload".to_vec();
    let final_body_for_server = final_body.clone();

    let server_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await.unwrap();

            let attempt = attempts_for_server.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                // Advertise 400 KiB, send 300 KiB (> 256 KiB buffer so partial bytes
                // hit disk), then close the connection mid-stream.
                let headers = "HTTP/1.1 200 OK\r\nContent-Length: 400000\r\nConnection: close\r\n\r\n";
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(&vec![0xCCu8; 300_000]).await.unwrap();
                stream.flush().await.unwrap();
                drop(stream);
            } else {
                // Before sending the retry response, the partial file from attempt 1
                // must already have been removed.
                removed_for_server.store(!dest_for_server.exists(), Ordering::SeqCst);
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    final_body_for_server.len()
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(&final_body_for_server).await.unwrap();
                stream.flush().await.unwrap();
            }
        }
    });

    let mut c = GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &format!("http://{addr}")).unwrap();
    c.download("RETRY1", &dest, &DownloadExpectation::default())
        .await
        .unwrap();
    server_task.await.unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        partial_removed_before_retry.load(Ordering::SeqCst),
        "partial file must be removed before the retry request is issued"
    );
    assert_eq!(std::fs::read(&dest).unwrap(), final_body);
}

#[test]
fn download_uses_bufwriter_and_avoids_per_file_sync_all() {
    let src = include_str!("../src/http.rs");
    let start = src
        .find("async fn download_cancellable(")
        .expect("GraphClient::download_cancellable not found in http.rs");
    let end = src[start..]
        .find("async fn upload_new_cancellable(")
        .expect("upload_new_cancellable not found after download_cancellable in http.rs");
    let download_fn = &src[start..start + end];

    assert!(
        download_fn.contains("BufWriter::with_capacity(DOWNLOAD_WRITE_BUFFER_BYTES"),
        "GraphClient::download must buffer writes using BufWriter::with_capacity(DOWNLOAD_WRITE_BUFFER_BYTES, ...)"
    );
    assert!(
        download_fn.contains("writer.flush().await"),
        "GraphClient::download must flush the BufWriter before returning"
    );
    assert!(
        !download_fn.contains("sync_all") && !download_fn.contains("sync_data"),
        "GraphClient::download must not call per-file sync_all or sync_data"
    );
}

#[tokio::test]
async fn small_upload_refuses_to_overwrite_and_reports_name_conflicts() {
    let server = mock_server().await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/PARENT:/Note%20%C3%A9t%C3%A9%2Etxt:/content"))
        .and(query_param("@microsoft.graph.conflictBehavior", "fail"))
        .and(body_bytes(b"salut".to_vec()))
        .respond_with(ResponseTemplate::new(201).set_body_json(item_json("NEW", "Note été.txt", "e1")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/PARENT:/pris:/content"))
        .respond_with(ResponseTemplate::new(409))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::write(&src, b"salut").unwrap();

    let mut c = client(&server);
    let item = c.upload_new("PARENT", "Note été.txt", &src).await.unwrap();
    assert_eq!(
        (item.id.as_str(), item.etag.as_deref(), item.quick_xor_hash.as_deref()),
        ("NEW", Some("e1"), Some("HASH"))
    );
    assert_eq!(item.parent_id.as_deref(), Some("PARENT"));
    assert!(matches!(
        c.upload_new("PARENT", "pris", &src).await,
        Err(GraphError::NameConflict)
    ));
}

#[tokio::test]
async fn replace_and_delete_are_guarded_by_the_etag() {
    let server = mock_server().await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/ID/content"))
        .and(header("if-match", "bon"))
        .respond_with(ResponseTemplate::new(200).set_body_json(item_json("ID", "a", "e2")))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/ID/content"))
        .respond_with(ResponseTemplate::new(412))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/ID"))
        .and(header("if-match", "bon"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/ID"))
        .respond_with(ResponseTemplate::new(412))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/me/drive/items/PARTI"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::write(&src, b"v2").unwrap();
    let mut c = client(&server);
    assert_eq!(
        c.upload_replace("ID", "bon", &src).await.unwrap().etag.as_deref(),
        Some("e2")
    );
    assert!(matches!(
        c.upload_replace("ID", "vieux", &src).await,
        Err(GraphError::PreconditionFailed)
    ));
    c.delete("ID", Some("bon")).await.unwrap();
    assert!(matches!(
        c.delete("ID", Some("vieux")).await,
        Err(GraphError::PreconditionFailed)
    ));
    assert!(matches!(c.delete("PARTI", None).await, Err(GraphError::NotFound)));
}

#[tokio::test]
async fn create_folder_posts_to_children() {
    let server = mock_server().await;
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT/children"))
        .and(wiremock::matchers::body_partial_json(serde_json::json!({
            "name": "Projets", "folder": {}, "@microsoft.graph.conflictBehavior": "fail"
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "F", "name": "Projets", "folder": {"childCount": 0}, "parentReference": {"id": "PARENT"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let item = client(&server).create_folder("PARENT", "Projets").await.unwrap();
    assert!(item.is_folder);
    assert_eq!(item.id, "F");
}

#[tokio::test]
async fn large_upload_goes_through_a_session_in_ordered_chunks() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/1", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/gros%2Ebin:/createUploadSession"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    for (range, chunk, last) in [
        ("bytes 0-999/2500", &data[0..1000], false),
        ("bytes 1000-1999/2500", &data[1000..2000], false),
        ("bytes 2000-2499/2500", &data[2000..2500], true),
    ] {
        let resp = if last {
            ResponseTemplate::new(201).set_body_json(item_json("BIG", "gros.bin", "e1"))
        } else {
            ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["x-"]}))
        };
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(header("content-range", range))
            .and(body_bytes(chunk.to_vec()))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("gros.bin");
    std::fs::write(&src, &data).unwrap();
    let mut c = client(&server).with_upload_limits(2000, 1000);
    let item = c.upload_new("PARENT", "gros.bin", &src).await.unwrap();
    assert_eq!(item.id, "BIG");

    // The session URL is pre-authenticated: the token must not be sent to it.
    let leaked = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.url.path() == "/session/1" && r.headers.contains_key("authorization"));
    assert!(!leaked, "the token was sent to the session URL");
}

#[tokio::test]
async fn move_is_a_single_patch_and_reports_name_conflicts() {
    let server = mock_server().await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/F1"))
        .and(header("if-match", "e1"))
        .and(body_json(
            serde_json::json!({"name": "b.txt", "parentReference": {"id": "DEST"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(item_json("F1", "b.txt", "e2")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/F2"))
        .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
            "error": {"code": "nameAlreadyExists", "message": "pris"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/F3"))
        .and(header("if-match", "stale"))
        .respond_with(ResponseTemplate::new(412).set_body_json(serde_json::json!({
            "error": {"code": "resourceModified", "message": "etag mismatch"}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let mut c = client(&server);
    let moved = c.move_item("F1", "DEST", "b.txt", Some("e1")).await.unwrap();
    assert_eq!(
        (moved.id.as_str(), moved.name.as_str(), moved.etag.as_deref()),
        ("F1", "b.txt", Some("e2"))
    );
    assert!(matches!(
        c.move_item("F2", "DEST", "b.txt", None).await,
        Err(GraphError::NameConflict)
    ));
    assert!(matches!(
        c.move_item("F3", "DEST", "b.txt", Some("stale")).await,
        Err(GraphError::PreconditionFailed)
    ));
}

#[tokio::test]
async fn a_ranged_download_asks_for_the_bytes_and_cuts_a_whole_answer() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/A/content"))
        .and(header("range", "bytes=10-14"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("Content-Range", "bytes 10-14/20")
                .set_body_bytes(b"klmno".to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;
    // This server ignores ranges and answers with the whole file.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/B/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abcdefghij".to_vec()))
        .mount(&server)
        .await;
    let c = client(&server);
    assert_eq!(c.download_range("A", 10, 5).await.unwrap(), b"klmno");
    assert_eq!(c.download_range("B", 2, 3).await.unwrap(), b"cde");
    assert_eq!(c.download_range("B", 8, 50).await.unwrap(), b"ij");
    assert_eq!(c.download_range("B", 0, 0).await.unwrap(), b"");
}

#[tokio::test]
async fn empty_file_uploads_send_explicit_content_length() {
    let server = mock_server().await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/P:/empty%2Etxt:/content"))
        .and(header("content-length", "0"))
        .respond_with(ResponseTemplate::new(201).set_body_json(item_json("E1", "empty.txt", "e1")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/E1/content"))
        .and(header("content-length", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(item_json("E1", "empty.txt", "e2")))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.txt");
    std::fs::write(&empty, b"").unwrap();

    let mut c = client(&server);
    let created = c.upload_new("P", "empty.txt", &empty).await.unwrap();
    assert_eq!(created.id, "E1");
    let replaced = c.upload_replace("E1", "e1", &empty).await.unwrap();
    assert_eq!(replaced.etag.as_deref(), Some("e2"));
}

struct RangeResponder {
    data: Vec<u8>,
    delay: Duration,
}

impl Respond for RangeResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let range = request
            .headers
            .get("range")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes="))
            .and_then(|s| s.split_once('-'))
            .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)));
        let Some((start, end)) = range else {
            return ResponseTemplate::new(400);
        };
        let end_exclusive = (end + 1).min(self.data.len());
        let slice = self.data.get(start..end_exclusive).unwrap_or_default().to_vec();
        let mut resp = ResponseTemplate::new(206)
            .insert_header(
                "Content-Range",
                format!("bytes {start}-{}/{}", end_exclusive.saturating_sub(1), self.data.len()),
            )
            .set_body_bytes(slice);
        if !self.delay.is_zero() {
            resp = resp.set_delay(self.delay);
        }
        resp
    }
}

#[tokio::test]
async fn ranged_download_caches_redirected_cdn_url_without_leaking_token() {
    let graph = mock_server().await;
    let cdn = mock_server().await;
    let payload: Vec<u8> = (0..100u8).collect();
    let cdn_url = format!("{}/blob?sig=preauth", cdn.uri());

    Mock::given(method("GET"))
        .and(path("/me/drive/items/ITEM1/content"))
        .and(header("authorization", "Bearer jeton"))
        .and(header("if-match", "\"e1\""))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", cdn_url))
        .expect(1)
        .mount(&graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/blob"))
        .and(query_param("sig", "preauth"))
        .and(header("if-match", "\"e1\""))
        .respond_with(RangeResponder {
            data: payload.clone(),
            delay: Duration::ZERO,
        })
        .expect(10)
        .mount(&cdn)
        .await;

    let c = client(&graph);
    let c_clone = c.clone();
    for i in 0..10u64 {
        let active = if i < 5 { &c } else { &c_clone };
        let chunk = active
            .download_range_matching("ITEM1", i * 10, 10, Some("\"e1\""))
            .await
            .unwrap();
        assert_eq!(chunk, payload[(i * 10) as usize..((i + 1) * 10) as usize]);
    }

    let graph_reqs = graph.received_requests().await.unwrap();
    let cdn_reqs = cdn.received_requests().await.unwrap();
    assert_eq!(graph_reqs.len(), 1);
    assert_eq!(cdn_reqs.len(), 10);
    assert!(
        cdn_reqs.iter().all(|r| !r.headers.contains_key("authorization")),
        "Bearer token must never be sent to cached CDN URLs"
    );
}

async fn assert_stale_cdn_status_evicts_and_refreshes(stale_status: u16) {
    let graph = mock_server().await;
    let cdn = mock_server().await;
    let payload: Vec<u8> = b"0123456789abcdef".to_vec();

    // First redirect points to /blob-v1, second redirect points to /blob-v2.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/STALE/content"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/blob-v1", cdn.uri())))
        .up_to_n_times(1)
        .expect(1)
        .mount(&graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/STALE/content"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/blob-v2", cdn.uri())))
        .expect(1)
        .mount(&graph)
        .await;

    // /blob-v1 succeeds once, then fails with the stale status (401/403/404/410).
    Mock::given(method("GET"))
        .and(path("/blob-v1"))
        .respond_with(RangeResponder {
            data: payload.clone(),
            delay: Duration::ZERO,
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&cdn)
        .await;
    Mock::given(method("GET"))
        .and(path("/blob-v1"))
        .respond_with(ResponseTemplate::new(stale_status))
        .expect(1)
        .mount(&cdn)
        .await;

    // /blob-v2 serves the refreshed fallback request and subsequent cached hits.
    Mock::given(method("GET"))
        .and(path("/blob-v2"))
        .respond_with(RangeResponder {
            data: payload.clone(),
            delay: Duration::ZERO,
        })
        .expect(2)
        .mount(&cdn)
        .await;

    let c = client(&graph);
    assert_eq!(c.download_range("STALE", 0, 4).await.unwrap(), b"0123");
    assert_eq!(c.download_range("STALE", 4, 4).await.unwrap(), b"4567");
    assert_eq!(c.download_range("STALE", 8, 4).await.unwrap(), b"89ab");

    let cdn_reqs = cdn.received_requests().await.unwrap();
    assert!(
        cdn_reqs.iter().all(|r| !r.headers.contains_key("authorization")),
        "Bearer token leaked to CDN on status {stale_status}"
    );
}

#[tokio::test]
async fn cached_download_url_stale_statuses_evict_and_fallback_to_graph() {
    for status in [401, 403, 404, 410] {
        assert_stale_cdn_status_evicts_and_refreshes(status).await;
    }
}

#[tokio::test]
async fn cached_download_url_412_evicts_and_returns_precondition_failed_without_fallback() {
    let graph = mock_server().await;
    let cdn = mock_server().await;
    let payload: Vec<u8> = b"abcdefghij".to_vec();

    Mock::given(method("GET"))
        .and(path("/me/drive/items/ETAG/content"))
        .and(header("authorization", "Bearer jeton"))
        .and(header("if-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/blob", cdn.uri())))
        .expect(2)
        .mount(&graph)
        .await;

    // First CDN request succeeds, second returns 412, third (after cache eviction + Graph miss) also returns 412.
    Mock::given(method("GET"))
        .and(path("/blob"))
        .and(header("if-match", "\"v1\""))
        .respond_with(RangeResponder {
            data: payload,
            delay: Duration::ZERO,
        })
        .up_to_n_times(1)
        .expect(1)
        .mount(&cdn)
        .await;
    Mock::given(method("GET"))
        .and(path("/blob"))
        .and(header("if-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(412))
        .expect(2)
        .mount(&cdn)
        .await;

    let c = client(&graph);
    assert_eq!(
        c.download_range_matching("ETAG", 0, 5, Some("\"v1\"")).await.unwrap(),
        b"abcde"
    );
    assert_eq!(graph.received_requests().await.unwrap().len(), 1);

    // Cache hit gets 412: must NOT fall back to Graph, must return PreconditionFailed, and must evict the entry.
    let err = c
        .download_range_matching("ETAG", 5, 5, Some("\"v1\""))
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::PreconditionFailed));
    assert_eq!(
        graph.received_requests().await.unwrap().len(),
        1,
        "412 on cached URL must not fall back to Graph"
    );

    // Subsequent call must miss the cache and hit Graph again (confirming eviction).
    let err2 = c
        .download_range_matching("ETAG", 5, 5, Some("\"v1\""))
        .await
        .unwrap_err();
    assert!(matches!(err2, GraphError::PreconditionFailed));
    assert_eq!(graph.received_requests().await.unwrap().len(), 2);
}

struct NoHeader(&'static str);

impl Match for NoHeader {
    fn matches(&self, request: &Request) -> bool {
        !request.headers.contains_key(self.0)
    }
}

#[tokio::test]
async fn cached_download_url_isolates_etags_and_respects_ttl() {
    let graph = mock_server().await;
    let cdn = mock_server().await;

    // Distinct If-Match values resolve and cache separate CDN URLs.
    Mock::given(method("GET"))
        .and(path("/me/drive/items/VER/content"))
        .and(header("if-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/v1", cdn.uri())))
        .expect(1)
        .mount(&graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/VER/content"))
        .and(header("if-match", "\"v2\""))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/v2", cdn.uri())))
        .expect(1)
        .mount(&graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/VER/content"))
        .and(NoHeader("if-match"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/none", cdn.uri())))
        .expect(1)
        .mount(&graph)
        .await;

    for (p, body) in [
        ("/v1", b"aaaaa".to_vec()),
        ("/v2", b"bbbbb".to_vec()),
        ("/none", b"ccccc".to_vec()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(RangeResponder {
                data: body,
                delay: Duration::ZERO,
            })
            .expect(2)
            .mount(&cdn)
            .await;
    }

    let c = client(&graph);
    assert_eq!(
        c.download_range_matching("VER", 0, 5, Some("\"v1\"")).await.unwrap(),
        b"aaaaa"
    );
    assert_eq!(
        c.download_range_matching("VER", 0, 5, Some("\"v2\"")).await.unwrap(),
        b"bbbbb"
    );
    assert_eq!(c.download_range_matching("VER", 0, 5, None).await.unwrap(), b"ccccc");
    // Second pass reuses each eTag's own cached URL without hitting Graph again.
    assert_eq!(
        c.download_range_matching("VER", 0, 5, Some("\"v1\"")).await.unwrap(),
        b"aaaaa"
    );
    assert_eq!(
        c.download_range_matching("VER", 0, 5, Some("\"v2\"")).await.unwrap(),
        b"bbbbb"
    );
    assert_eq!(c.download_range_matching("VER", 0, 5, None).await.unwrap(), b"ccccc");

    // Expired TTL entries must not be reused.
    let ttl_graph = mock_server().await;
    let ttl_cdn = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/TTL/content"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/old", ttl_cdn.uri())))
        .up_to_n_times(1)
        .expect(1)
        .mount(&ttl_graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/TTL/content"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", format!("{}/fresh", ttl_cdn.uri())))
        .expect(1)
        .mount(&ttl_graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(RangeResponder {
            data: b"old!!".to_vec(),
            delay: Duration::ZERO,
        })
        .expect(2)
        .mount(&ttl_cdn)
        .await;
    Mock::given(method("GET"))
        .and(path("/fresh"))
        .respond_with(RangeResponder {
            data: b"fresh".to_vec(),
            delay: Duration::ZERO,
        })
        .expect(1)
        .mount(&ttl_cdn)
        .await;

    let short_ttl_client = client(&ttl_graph).with_download_url_ttl(Duration::from_millis(60));
    assert_eq!(short_ttl_client.download_range("TTL", 0, 5).await.unwrap(), b"old!!");
    assert_eq!(short_ttl_client.download_range("TTL", 0, 5).await.unwrap(), b"old!!");
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(short_ttl_client.download_range("TTL", 0, 5).await.unwrap(), b"fresh");
}

async fn run_100_chunk_benchmark(ttl: Option<Duration>, delay: Duration) -> (usize, usize, Duration) {
    let graph = mock_server().await;
    let cdn = mock_server().await;
    let chunk_len = 64usize;
    let chunks = 100usize;
    let payload: Vec<u8> = (0..(chunk_len * chunks)).map(|i| (i % 251) as u8).collect();
    let cdn_url = format!("{}/blob?sig=bench", cdn.uri());

    let mut redirect = ResponseTemplate::new(302).insert_header("Location", cdn_url);
    if !delay.is_zero() {
        redirect = redirect.set_delay(delay);
    }
    Mock::given(method("GET"))
        .and(path("/me/drive/items/BENCH/content"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(redirect)
        .mount(&graph)
        .await;
    Mock::given(method("GET"))
        .and(path("/blob"))
        .and(query_param("sig", "bench"))
        .respond_with(RangeResponder {
            data: payload.clone(),
            delay,
        })
        .mount(&cdn)
        .await;

    let c = match ttl {
        Some(t) => client(&graph).with_download_url_ttl(t),
        None => client(&graph),
    };

    let started = Instant::now();
    for i in 0..chunks {
        let offset = (i * chunk_len) as u64;
        let bytes = c
            .download_range_matching("BENCH", offset, chunk_len as u64, Some("\"bench-v1\""))
            .await
            .unwrap();
        assert_eq!(bytes, payload[i * chunk_len..(i + 1) * chunk_len]);
    }
    let elapsed = started.elapsed();

    let graph_reqs = graph.received_requests().await.unwrap().len();
    let cdn_reqs = cdn.received_requests().await.unwrap();
    assert!(cdn_reqs.iter().all(|r| !r.headers.contains_key("authorization")));
    (graph_reqs, cdn_reqs.len(), elapsed)
}

#[tokio::test]
async fn benchmark_100_sequential_ranged_reads_before_and_after_caching() {
    let delay = Duration::from_millis(10);
    let (uncached_graph, uncached_cdn, uncached_elapsed) = run_100_chunk_benchmark(Some(Duration::ZERO), delay).await;
    let (cached_graph, cached_cdn, cached_elapsed) = run_100_chunk_benchmark(None, delay).await;

    eprintln!(
        "100-chunk benchmark (10 ms server delay): uncached={} graph + {} cdn ({} total) in {:.1} ms; cached={} graph + {} cdn ({} total) in {:.1} ms",
        uncached_graph,
        uncached_cdn,
        uncached_graph + uncached_cdn,
        uncached_elapsed.as_secs_f64() * 1000.0,
        cached_graph,
        cached_cdn,
        cached_graph + cached_cdn,
        cached_elapsed.as_secs_f64() * 1000.0,
    );

    assert_eq!(uncached_graph, 100);
    assert_eq!(uncached_cdn, 100);
    assert_eq!(cached_graph, 1);
    assert_eq!(cached_cdn, 100);
    assert!(
        cached_elapsed < uncached_elapsed,
        "cached download ({cached_elapsed:?}) should be faster than uncached ({uncached_elapsed:?})"
    );
}

#[tokio::test]
async fn upload_replace_rejects_empty_if_match_without_network_calls() {
    let server = mock_server().await;
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("small.bin");
    std::fs::write(&small, b"hello").unwrap();
    let large = dir.path().join("large.bin");
    std::fs::write(&large, vec![42u8; 2500]).unwrap();

    let mut c = client(&server).with_upload_limits(2000, 1000);
    assert!(matches!(
        c.upload_replace("ID", "", &small).await,
        Err(GraphError::PreconditionFailed)
    ));
    assert!(matches!(
        c.upload_replace("ID", "", &large).await,
        Err(GraphError::PreconditionFailed)
    ));
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no HTTP requests should be sent when if_match is empty"
    );
}

#[tokio::test]
async fn chunked_upload_replace_sends_if_match_on_session_and_every_chunk_without_auth() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/replace", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/ID/createUploadSession"))
        .and(header("authorization", "Bearer jeton"))
        .and(header("if-match", "etag-v1"))
        .and(body_json(serde_json::json!({
            "item": { "@microsoft.graph.conflictBehavior": "replace" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;

    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    for (range, chunk, last) in [
        ("bytes 0-999/2500", &data[0..1000], false),
        ("bytes 1000-1999/2500", &data[1000..2000], false),
        ("bytes 2000-2499/2500", &data[2000..2500], true),
    ] {
        let resp = if last {
            ResponseTemplate::new(200).set_body_json(item_json("ID", "gros.bin", "etag-v2"))
        } else {
            ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["x-"]}))
        };
        Mock::given(method("PUT"))
            .and(path("/session/replace"))
            .and(header("content-range", range))
            .and(header("if-match", "etag-v1"))
            .and(body_bytes(chunk.to_vec()))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
    }

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("gros.bin");
    std::fs::write(&src, &data).unwrap();
    let mut c = client(&server).with_upload_limits(2000, 1000);
    let item = c.upload_replace("ID", "etag-v1", &src).await.unwrap();
    assert_eq!(item.id, "ID");
    assert_eq!(item.etag.as_deref(), Some("etag-v2"));

    let leaked = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.url.path() == "/session/replace" && r.headers.contains_key("authorization"));
    assert!(
        !leaked,
        "the token must not be sent to the pre-authenticated session URL"
    );
}

#[tokio::test]
async fn chunked_upload_replace_412_on_intermediate_chunk_deletes_session() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/replace-mid", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/ID/createUploadSession"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/replace-mid"))
        .and(header("content-range", "bytes 0-999/2500"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/replace-mid"))
        .and(header("content-range", "bytes 1000-1999/2500"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/session/replace-mid"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("gros.bin");
    std::fs::write(&src, vec![9u8; 2500]).unwrap();
    let mut c = client(&server).with_upload_limits(2000, 1000);
    let err = c.upload_replace("ID", "etag-v1", &src).await.unwrap_err();
    assert!(matches!(err, GraphError::PreconditionFailed));

    // Only 1 POST + 2 PUTs + 1 DELETE (no retry and no third chunk).
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 4);
}

#[tokio::test]
async fn chunked_upload_replace_412_on_final_chunk_deletes_session() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/replace-final", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/ID/createUploadSession"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/replace-final"))
        .and(header("content-range", "bytes 0-999/2500"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/replace-final"))
        .and(header("content-range", "bytes 1000-1999/2500"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["2000-"]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/replace-final"))
        .and(header("content-range", "bytes 2000-2499/2500"))
        .and(header("if-match", "etag-v1"))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/session/replace-final"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("gros.bin");
    std::fs::write(&src, vec![9u8; 2500]).unwrap();
    let mut c = client(&server).with_upload_limits(2000, 1000);
    let err = c.upload_replace("ID", "etag-v1", &src).await.unwrap_err();
    assert!(matches!(err, GraphError::PreconditionFailed));

    // Only 1 POST + 3 PUTs + 1 DELETE (no retry).
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 5);
}

#[tokio::test]
async fn chunked_upload_new_omits_if_match() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/new", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/new%2Ebin:/createUploadSession"))
        .and(body_json(serde_json::json!({
            "item": { "@microsoft.graph.conflictBehavior": "fail" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/new"))
        .and(header("content-range", "bytes 0-999/1500"))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/new"))
        .and(header("content-range", "bytes 1000-1499/1500"))
        .respond_with(ResponseTemplate::new(201).set_body_json(item_json("NEW", "new.bin", "e1")))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("new.bin");
    std::fs::write(&src, vec![5u8; 1500]).unwrap();
    let mut c = client(&server).with_upload_limits(1000, 1000);
    let item = c.upload_new("PARENT", "new.bin", &src).await.unwrap();
    assert_eq!(item.id, "NEW");

    let sent_if_match = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.headers.contains_key("if-match"));
    assert!(!sent_if_match, "upload_new must not send If-Match");
}

fn item_json_without_hash(id: &str, name: &str, size: u64, etag: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": name, "size": size, "eTag": etag, "cTag": "c",
        "parentReference": {"id": "PARENT"},
        "file": {}
    })
}

struct MutateFileResponder {
    path: std::path::PathBuf,
    new_bytes: Vec<u8>,
    response: ResponseTemplate,
}

impl wiremock::Respond for MutateFileResponder {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        std::fs::write(&self.path, &self.new_bytes).unwrap();
        let next_mtime = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_900_000_000);
        std::fs::File::options()
            .write(true)
            .open(&self.path)
            .unwrap()
            .set_modified(next_mtime)
            .unwrap();
        self.response.clone()
    }
}

#[tokio::test]
async fn session_upload_mutated_between_chunks_deletes_session_and_returns_local_file_changed() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/mutate", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/mut%2Ebin:/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("mut.bin");
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &data).unwrap();

    // Mutate the file while chunk 1 is being processed by the server.
    let mut mutated = data.clone();
    mutated[1500] ^= 0xFF;
    Mock::given(method("PUT"))
        .and(path("/session/mutate"))
        .and(header("content-range", "bytes 0-999/2500"))
        .respond_with(MutateFileResponder {
            path: src.clone(),
            new_bytes: mutated,
            response: ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})),
        })
        .expect(1)
        .mount(&server)
        .await;
    // Chunk 2 must never be sent once the file changed.
    Mock::given(method("PUT"))
        .and(path("/session/mutate"))
        .and(header("content-range", "bytes 1000-1999/2500"))
        .respond_with(ResponseTemplate::new(202))
        .expect(0)
        .mount(&server)
        .await;
    // The client must cancel the partial upload session with HTTP DELETE.
    Mock::given(method("DELETE"))
        .and(path("/session/mutate"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let mut c = client(&server).with_upload_limits(2000, 1000);
    let err = c.upload_new("PARENT", "mut.bin", &src).await.unwrap_err();
    assert!(matches!(err, GraphError::LocalFileChanged), "got {err:?}");
}

#[tokio::test]
async fn session_upload_truncated_between_chunks_deletes_session_and_returns_local_file_changed() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/trunc", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/trunc%2Ebin:/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("trunc.bin");
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 199) as u8).collect();
    std::fs::write(&src, &data).unwrap();

    Mock::given(method("PUT"))
        .and(path("/session/trunc"))
        .and(header("content-range", "bytes 0-999/2500"))
        .respond_with(MutateFileResponder {
            path: src.clone(),
            new_bytes: b"short".to_vec(),
            response: ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})),
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/session/trunc"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    let mut c = client(&server).with_upload_limits(2000, 1000);
    let err = c.upload_new("PARENT", "trunc.bin", &src).await.unwrap_err();
    assert!(matches!(err, GraphError::LocalFileChanged), "got {err:?}");
}

#[tokio::test]
async fn uploads_populate_missing_quick_xor_hash_for_simple_and_session_uploads() {
    let server = mock_server().await;

    // 1. Simple upload where Graph omits quickXorHash.
    let small_bytes = b"hello without hash";
    Mock::given(method("PUT"))
        .and(path("/me/drive/items/PARENT:/small%2Etxt:/content"))
        .respond_with(ResponseTemplate::new(201).set_body_json(item_json_without_hash(
            "SMALL",
            "small.txt",
            small_bytes.len() as u64,
            "e1",
        )))
        .expect(1)
        .mount(&server)
        .await;

    // 2. Session upload where Graph omits quickXorHash.
    let upload_url = format!("{}/session/nohash", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/big%2Ebin:/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;
    let big_bytes: Vec<u8> = (0..2500u32).map(|i| ((i * 31) % 251) as u8).collect();
    for (range, chunk, last) in [
        ("bytes 0-999/2500", &big_bytes[0..1000], false),
        ("bytes 1000-1999/2500", &big_bytes[1000..2000], false),
        ("bytes 2000-2499/2500", &big_bytes[2000..2500], true),
    ] {
        let resp = if last {
            ResponseTemplate::new(201).set_body_json(item_json_without_hash(
                "BIG",
                "big.bin",
                big_bytes.len() as u64,
                "e2",
            ))
        } else {
            ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["x-"]}))
        };
        Mock::given(method("PUT"))
            .and(path("/session/nohash"))
            .and(header("content-range", range))
            .and(body_bytes(chunk.to_vec()))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
    }

    let dir = tempfile::tempdir().unwrap();
    let small_path = dir.path().join("small.txt");
    std::fs::write(&small_path, small_bytes).unwrap();
    let big_path = dir.path().join("big.bin");
    std::fs::write(&big_path, &big_bytes).unwrap();

    let mut c = client(&server).with_upload_limits(2000, 1000);
    let small = c.upload_new("PARENT", "small.txt", &small_path).await.unwrap();
    assert_eq!(
        small.quick_xor_hash.as_deref(),
        Some(bd_hash::hash_bytes(small_bytes).as_str())
    );

    let big = c.upload_new("PARENT", "big.bin", &big_path).await.unwrap();
    assert_eq!(
        big.quick_xor_hash.as_deref(),
        Some(bd_hash::hash_bytes(&big_bytes).as_str())
    );
}

#[tokio::test]
async fn session_upload_resync_recomputes_quick_xor_hash_accurately() {
    let server = mock_server().await;
    let upload_url = format!("{}/session/resync", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/resync%2Ebin:/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .expect(1)
        .mount(&server)
        .await;

    let data: Vec<u8> = (0..2500u32).map(|i| ((i * 17 + 5) % 251) as u8).collect();

    // First attempt of chunk 2 fails with 416, and GET session rolls back to offset 0.
    Mock::given(method("PUT"))
        .and(path("/session/resync"))
        .and(header("content-range", "bytes 1000-1999/2500"))
        .respond_with(ResponseTemplate::new(416))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/session/resync"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"nextExpectedRanges": ["0-"]})))
        .expect(1)
        .mount(&server)
        .await;

    // Chunk 1 will be sent twice (initially, and after rollback to 0).
    Mock::given(method("PUT"))
        .and(path("/session/resync"))
        .and(header("content-range", "bytes 0-999/2500"))
        .and(body_bytes(data[0..1000].to_vec()))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["1000-"]})))
        .expect(2)
        .mount(&server)
        .await;
    // Second attempt of chunk 2 succeeds.
    Mock::given(method("PUT"))
        .and(path("/session/resync"))
        .and(header("content-range", "bytes 1000-1999/2500"))
        .and(body_bytes(data[1000..2000].to_vec()))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["2000-"]})))
        .expect(1)
        .mount(&server)
        .await;
    // Final chunk returns item without quickXorHash.
    Mock::given(method("PUT"))
        .and(path("/session/resync"))
        .and(header("content-range", "bytes 2000-2499/2500"))
        .and(body_bytes(data[2000..2500].to_vec()))
        .respond_with(ResponseTemplate::new(201).set_body_json(item_json_without_hash(
            "RS1",
            "resync.bin",
            data.len() as u64,
            "e1",
        )))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("resync.bin");
    std::fs::write(&src, &data).unwrap();

    let mut c = client(&server).with_upload_limits(2000, 1000);
    let item = c.upload_new("PARENT", "resync.bin", &src).await.unwrap();
    assert_eq!(item.id, "RS1");
    assert_eq!(
        item.quick_xor_hash.as_deref(),
        Some(bd_hash::hash_bytes(&data).as_str())
    );
}

/// Spawns a raw TCP server that sends a fixed raw HTTP response for every request,
/// returning its base URL and an atomic counter of received requests.
async fn raw_http_server(response: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock.write_all(&response).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn download_retries_on_quickxor_mismatch_and_recovers() {
    let server = mock_server().await;
    let good = b"good payload bytes".to_vec();
    let bad = b"BAD! payload bytes".to_vec();
    Mock::given(method("GET"))
        .and(path("/me/drive/items/F1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bad))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/F1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(good.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("f.bin");
    let expected = DownloadExpectation {
        size: Some(good.len() as u64),
        quick_xor_hash: Some(bd_hash::hash_bytes(&good)),
        if_match: None,
    };
    let receipt = client(&server).download("F1", &dest, &expected).await.unwrap();
    assert_eq!(receipt.bytes, good.len() as u64);
    assert_eq!(receipt.quick_xor_hash, bd_hash::hash_bytes(&good));
    assert_eq!(std::fs::read(&dest).unwrap(), good);
}

#[tokio::test]
async fn download_rejects_persistent_hash_mismatch_and_removes_file() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/CORRUPT/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"corrupted".to_vec()))
        .expect(8)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("corrupt.bin");
    let expected = DownloadExpectation {
        size: Some(9),
        quick_xor_hash: Some(bd_hash::hash_bytes(b"authentic")),
        if_match: None,
    };
    let err = client(&server).download("CORRUPT", &dest, &expected).await.unwrap_err();
    assert!(
        matches!(err, GraphError::IntegrityMismatch(_)),
        "unexpected error: {err}"
    );
    assert!(!dest.exists(), "incomplete or corrupted file must be deleted");
}

#[tokio::test]
async fn download_does_not_retry_on_412_precondition_failed() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/STALE/content"))
        .and(header("if-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("stale.bin");
    let expected = DownloadExpectation {
        size: Some(10),
        quick_xor_hash: None,
        if_match: Some("\"v1\"".into()),
    };
    let err = client(&server).download("STALE", &dest, &expected).await.unwrap_err();
    assert!(matches!(err, GraphError::PreconditionFailed), "unexpected error: {err}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn download_without_expected_hash_still_checks_size_and_computes_receipt() {
    let server = mock_server().await;
    let payload = b"hello world".to_vec();
    Mock::given(method("GET"))
        .and(path("/me/drive/items/NOHASH/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("ok.bin");
    let ok_expected = DownloadExpectation {
        size: Some(payload.len() as u64),
        quick_xor_hash: None,
        if_match: None,
    };
    let receipt = client(&server).download("NOHASH", &dest, &ok_expected).await.unwrap();
    assert_eq!(receipt.bytes, payload.len() as u64);
    assert_eq!(receipt.quick_xor_hash, bd_hash::hash_bytes(&payload));

    let bad_dest = dir.path().join("bad-size.bin");
    let wrong_size = DownloadExpectation {
        size: Some(999),
        quick_xor_hash: None,
        if_match: None,
    };
    let err = client(&server)
        .download("NOHASH", &bad_dest, &wrong_size)
        .await
        .unwrap_err();
    assert!(
        matches!(err, GraphError::IntegrityMismatch(_)),
        "unexpected error: {err}"
    );
    assert!(!bad_dest.exists());
}

#[tokio::test]
async fn download_rejects_truncated_200_body_and_removes_file() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec();
    let (base, hits) = raw_http_server(raw).await;
    let mut c = GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &base)
        .unwrap()
        .with_retry_backoff(Duration::from_millis(1));
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("trunc.bin");
    let expected = DownloadExpectation {
        size: Some(100),
        quick_xor_hash: None,
        if_match: None,
    };
    let err = c.download("TRUNC", &dest, &expected).await.unwrap_err();
    assert!(
        matches!(err, GraphError::IntegrityMismatch(_) | GraphError::Http(_)),
        "unexpected error: {err}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        8,
        "truncated stream must retry up to MAX_ATTEMPTS"
    );
    assert!(!dest.exists(), "truncated temp file must be removed");
}

#[tokio::test]
async fn range_download_rejects_missing_or_misaligned_content_range() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/MISSING/content"))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(b"abcde".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/MISALIGNED/content"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("Content-Range", "bytes 0-4/20")
                .set_body_bytes(b"abcde".to_vec()),
        )
        .mount(&server)
        .await;

    let c = client(&server);
    let err1 = c.download_range("MISSING", 10, 5).await.unwrap_err();
    assert!(
        matches!(err1, GraphError::IntegrityMismatch(_)),
        "unexpected error: {err1}"
    );
    let err2 = c.download_range("MISALIGNED", 10, 5).await.unwrap_err();
    assert!(
        matches!(err2, GraphError::IntegrityMismatch(_)),
        "unexpected error: {err2}"
    );
}

#[tokio::test]
async fn range_download_rejects_short_206_body_and_truncated_200_fallback() {
    // 206 with chunked encoding declaring 10 bytes in Content-Range but sending only 3 bytes.
    let short_206 = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/10\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n".to_vec();
    let (base_206, hits_206) = raw_http_server(short_206).await;
    let c_206 = GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &base_206)
        .unwrap()
        .with_retry_backoff(Duration::from_millis(1));
    let err_206 = c_206.download_range("S206", 0, 10).await.unwrap_err();
    assert!(
        matches!(err_206, GraphError::IntegrityMismatch(_)),
        "unexpected error: {err_206}"
    );
    assert_eq!(hits_206.load(Ordering::SeqCst), 8);

    // 200 fallback with Content-Length: 20 that closes after 5 bytes.
    let trunc_200 = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\nabcde".to_vec();
    let (base_200, hits_200) = raw_http_server(trunc_200).await;
    let c_200 = GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &base_200)
        .unwrap()
        .with_retry_backoff(Duration::from_millis(1));
    let err_200 = c_200.download_range("T200", 0, 20).await.unwrap_err();
    assert!(
        matches!(err_200, GraphError::IntegrityMismatch(_) | GraphError::Http(_)),
        "unexpected error: {err_200}"
    );
    assert_eq!(hits_200.load(Ordering::SeqCst), 8);
}

#[tokio::test]
async fn web_url_and_item_web_actions_reject_non_https_and_encode_sharepoint_ids() {
    let server = mock_server().await;
    let mock_non_https = r#"{"id":"1","webUrl":"file:///tmp/canary.txt","sharepointIds":{"siteUrl":"https://contoso.sharepoint.com/sites/Team","listId":"1111&injected=1","listItemId":"42#frag"}}"#;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/1"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(mock_non_https, "application/json"))
        .mount(&server)
        .await;

    let mock_https_encoded = r#"{"id":"2","webUrl":"https://contoso.sharepoint.com/sites/Team/Doc.docx","sharepointIds":{"siteUrl":"https://contoso.sharepoint.com/sites/Team","listId":"1111&injected=1","listItemId":"42#frag"}}"#;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/2"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(mock_https_encoded, "application/json"))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/me/drive/items/1/createLink"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "link": { "webUrl": "javascript:alert(1)" } })),
        )
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/me/drive/items/2/createLink"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "link": { "webUrl": "https://1drv.ms/u/s!ValidLink" } })),
        )
        .mount(&server)
        .await;

    let c = client(&server);
    assert!(c.web_url("1").await.is_err());
    assert!(c.item_web_actions("1").await.is_err());
    assert!(c.view_link("1", "organization").await.is_err());

    let actions = c.item_web_actions("2").await.unwrap();
    assert_eq!(
        actions.view_online,
        "https://contoso.sharepoint.com/sites/Team/Doc.docx"
    );
    assert!(actions.share.contains("listId=1111%26injected%3D1"));
    assert!(actions.share.contains("listItemId=42%23frag"));
    assert!(actions.manage_access.contains("listId=1111%26injected%3D1"));
    assert!(actions.manage_access.contains("listItemId=42%23frag"));
    assert!(actions.version_history.contains("list=%7B1111%26injected%3D1%7D"));
    assert!(actions.version_history.contains("ID=42%23frag"));

    assert_eq!(
        c.view_link("2", "organization").await.unwrap(),
        "https://1drv.ms/u/s!ValidLink"
    );
}

#[tokio::test]
async fn download_reports_progress_and_aborts_immediately_on_cancel_cleaning_temp_file() {
    use bd_graph::CancelToken;
    use std::sync::Mutex;
    use tokio::io::AsyncWriteExt;

    // 1. Progress callbacks fire during a multi-chunk download.
    let server = mock_server().await;
    let payload = vec![42u8; 256 * 1024];
    Mock::given(method("GET"))
        .and(path("/me/drive/items/DL1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dl.bin");
    let seen = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let seen_cb = seen.clone();
    let token = CancelToken::new();
    let cb = move |done: u64, total: u64| {
        seen_cb.lock().unwrap().push((done, total));
    };
    client(&server)
        .download_cancellable("DL1", &dest, &DownloadExpectation::default(), Some(&token), Some(&cb))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    {
        let events = seen.lock().unwrap();
        assert!(!events.is_empty(), "expected at least one progress callback");
        assert_eq!(
            events.last().copied(),
            Some((payload.len() as u64, payload.len() as u64))
        );
        for w in events.windows(2) {
            assert!(w[1].0 >= w[0].0, "progress must be monotonic: {w:?}");
        }
    }

    // 2. Cancelling a stalled streaming download aborts promptly and removes the partial file.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
    let notify_server = first_chunk_sent.clone();
    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 1024];
        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req_buf).await;
        let headers = "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n";
        let _ = sock.write_all(headers.as_bytes()).await;
        let _ = sock.write_all(&[9u8; 16384]).await;
        let _ = sock.flush().await;
        notify_server.notify_one();
        // Stall indefinitely so only cancellation can terminate the download.
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    });

    let slow_client = GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &format!("http://{addr}")).unwrap();
    let partial = dir.path().join("partial.bin");
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let saw_progress = Arc::new(tokio::sync::Notify::new());
    let saw_progress_cb = saw_progress.clone();
    let cancel_on_progress = move |done: u64, _total: u64| {
        if done > 0 {
            saw_progress_cb.notify_one();
            cancel_trigger.cancel();
        }
    };

    let started = std::time::Instant::now();
    let err = slow_client
        .download_cancellable(
            "SLOW",
            &partial,
            &DownloadExpectation::default(),
            Some(&cancel),
            Some(&cancel_on_progress),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::Cancelled), "expected Cancelled, got {err:?}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "cancellation should abort promptly, took {:?}",
        started.elapsed()
    );
    assert!(!partial.exists(), "partial temp file must be deleted on cancellation");
    server_task.abort();
}

#[tokio::test]
async fn upload_session_reports_chunk_progress_and_supports_cancellation() {
    use bd_graph::CancelToken;
    use std::sync::Mutex;

    let server = mock_server().await;
    let upload_url = format!("{}/session/progress", server.uri());
    Mock::given(method("POST"))
        .and(path("/me/drive/items/PARENT:/big%2Ebin:/createUploadSession"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "uploadUrl": upload_url })))
        .mount(&server)
        .await;
    let data: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    for (range, last) in [
        ("bytes 0-999/2500", false),
        ("bytes 1000-1999/2500", false),
        ("bytes 2000-2499/2500", true),
    ] {
        let resp = if last {
            ResponseTemplate::new(201).set_body_json(item_json("BIGP", "big.bin", "e1"))
        } else {
            ResponseTemplate::new(202).set_body_json(serde_json::json!({"nextExpectedRanges": ["x-"]}))
        };
        Mock::given(method("PUT"))
            .and(path("/session/progress"))
            .and(header("content-range", range))
            .respond_with(resp)
            .mount(&server)
            .await;
    }

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big.bin");
    std::fs::write(&src, &data).unwrap();
    let c = client(&server).with_upload_limits(2000, 1000);

    // 1. Multi-chunk progress advances per chunk.
    let progress = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
    let progress_cb = progress.clone();
    let cb = move |done: u64, total: u64| {
        progress_cb.lock().unwrap().push((done, total));
    };
    let item = c
        .upload_new_cancellable("PARENT", "big.bin", &src, None, Some(&cb))
        .await
        .unwrap();
    assert_eq!(item.id, "BIGP");
    assert_eq!(
        *progress.lock().unwrap(),
        vec![(1000, 2500), (2000, 2500), (2500, 2500)]
    );

    // 2. Cancelling after the first chunk aborts the remaining chunks immediately.
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    let cancelled_cb = move |done: u64, _total: u64| {
        if done >= 1000 {
            cancel_trigger.cancel();
        }
    };
    let err = c
        .upload_new_cancellable("PARENT", "big.bin", &src, Some(&cancel), Some(&cancelled_cb))
        .await
        .unwrap_err();
    assert!(matches!(err, GraphError::Cancelled), "expected Cancelled, got {err:?}");
}

#[tokio::test]
async fn shared_with_me_and_cross_drive_delta_children_and_download() {
    let server = mock_server().await;
    let next_swm = format!("{}/swm-page-2", server.uri());
    Mock::given(method("GET"))
        .and(path("/me/drive/sharedWithMe"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "SWM1",
                "name": "Team Folder",
                "remoteItem": {
                    "id": "TARGETDIR",
                    "folder": {"childCount": 1},
                    "shared": {"scope": "users"},
                    "parentReference": {"driveId": "DRVOWNER"}
                }
            }],
            "@odata.nextLink": next_swm,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/swm-page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "SWM2",
                "name": "Report.docx",
                "remoteItem": {
                    "id": "TARGETFILE",
                    "size": 11,
                    "file": {},
                    "shared": {"scope": "users"},
                    "parentReference": {"driveId": "DRVOWNER"}
                }
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drives/DRVOWNER/items/TARGETDIR/delta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "CHILD1",
                "name": "hello.txt",
                "size": 5,
                "file": {},
                "parentReference": {"id": "TARGETDIR"}
            }],
            "@odata.deltaLink": format!("{}/delta-token", server.uri()),
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drives/DRVOWNER/items/TARGETDIR/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "value": [{
                "id": "CHILD1",
                "name": "hello.txt",
                "size": 5,
                "file": {},
                "parentReference": {"id": "TARGETDIR"}
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drives/DRVOWNER/items/CHILD1/content"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"hello".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let mut c = client(&server);
    let shared = DeltaSource::shared_with_me(&mut c).await.unwrap();
    assert_eq!(shared.len(), 2);
    assert!(shared[0].is_folder);
    assert_eq!(shared[0].remote_drive_id.as_deref(), Some("DRVOWNER"));
    assert_eq!(shared[0].remote_item_id.as_deref(), Some("TARGETDIR"));
    assert!(!shared[1].is_folder);
    assert_eq!(shared[1].size, 11);

    let delta = DeltaSource::item_delta_page(&mut c, "DRVOWNER", "TARGETDIR", None)
        .await
        .unwrap();
    assert_eq!(delta.changes.len(), 1);
    assert!(delta.delta_link.is_some());

    let (children, next) = DeltaSource::list_children_page(&mut c, "DRVOWNER", "TARGETDIR", None)
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].name, "hello.txt");
    assert!(next.is_none());

    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("hello.txt");
    c.download_from_drive("DRVOWNER", "CHILD1", &dest, &DownloadExpectation::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
}

#[tokio::test]
async fn account_info_keeps_partial_quota_and_zero_remaining_specific_to_each_drive() {
    let server = mock_server().await;
    for (endpoint, quota, expected) in [
        (
            "/me/drive",
            serde_json::json!({"total":500,"used":0}),
            (Some(500), Some(0), None),
        ),
        (
            "/drives/library",
            serde_json::json!({"total":500,"remaining":0}),
            (Some(500), None, Some(0)),
        ),
        (
            "/drives/over",
            serde_json::json!({"remaining":-10}),
            (None, None, Some(0)),
        ),
        ("/drives/unknown", serde_json::Value::Null, (None, None, None)),
    ] {
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(query_param("$select", "id,driveType,owner,quota,webUrl"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"quota":quota})))
            .expect(1)
            .mount(&server)
            .await;
        let mut graph = client(&server);
        if let Some(id) = endpoint.strip_prefix("/drives/") {
            graph = graph.for_drive(id);
        }
        let info = graph.account_info().await.unwrap();
        assert_eq!((info.quota_total, info.quota_used, info.quota_remaining), expected);
    }
}

#[tokio::test]
async fn socket_io_subscription_fetches_personal_and_sharepoint_endpoints() {
    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root/subscriptions/socketIo"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "sub-personal",
            "notificationUrl": "https://f3hb0mpua.svc.ms/zbaehwg/callback?snthgk=abc",
            "expirationDateTime": "2026-12-09T12:34:56Z"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/drives/b%21sp%2Ddrive/root/subscriptions/socketIo"))
        .and(header("authorization", "Bearer jeton"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "sub-sp",
            "notificationUrl": "https://sp.svc.ms/callback?token=xyz",
            "expirationDateTime": "2026-12-09T14:00:00.000Z"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let personal = client(&server).socket_io_subscription().await.unwrap();
    assert_eq!(personal.id.as_deref(), Some("sub-personal"));
    assert_eq!(
        personal.notification_url,
        "https://f3hb0mpua.svc.ms/zbaehwg/callback?snthgk=abc"
    );
    assert_eq!(personal.expiration_date_time.as_deref(), Some("2026-12-09T12:34:56Z"));

    let sp = client(&server)
        .for_drive("b!sp-drive")
        .socket_io_subscription()
        .await
        .unwrap();
    assert_eq!(sp.id.as_deref(), Some("sub-sp"));
    assert_eq!(sp.notification_url, "https://sp.svc.ms/callback?token=xyz");
    assert_eq!(sp.expiration_date_time.as_deref(), Some("2026-12-09T14:00:00.000Z"));
}

#[tokio::test]
async fn socket_io_subscription_errors_without_notification_url_and_test_doubles_return_none() {
    use bd_graph::{FakeDrive, MemoryDrive, PushSubscriptionSource};

    let server = mock_server().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/root/subscriptions/socketIo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "sub-empty"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server).socket_io_subscription().await.unwrap_err();
    assert!(matches!(err, GraphError::Status { status: 502, .. }));

    let fake = FakeDrive::new(10);
    assert_eq!(fake.socket_io_subscription().await.unwrap(), None);
    let mem = MemoryDrive::new();
    assert_eq!(mem.socket_io_subscription().await.unwrap(), None);
}
