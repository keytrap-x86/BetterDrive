//! The Graph client against a local fake HTTP server: checks the requests
//! sent (paths, headers, chunks) and how responses are mapped.

use std::sync::Arc;

use bd_auth::StaticToken;
use bd_graph::{DeltaSource, GraphClient, GraphError, RemoteDrive};
use bd_model::RemoteChange;
use wiremock::matchers::{body_bytes, body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> GraphClient {
    GraphClient::with_base(Arc::new(StaticToken("jeton".into())), &server.uri()).unwrap()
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    client(&server).download("A!1", &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 300_000]);
}

#[tokio::test]
async fn small_upload_refuses_to_overwrite_and_reports_name_conflicts() {
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/me/drive/items/F1"))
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

    let mut c = client(&server);
    let moved = c.move_item("F1", "DEST", "b.txt").await.unwrap();
    assert_eq!(
        (moved.id.as_str(), moved.name.as_str(), moved.etag.as_deref()),
        ("F1", "b.txt", Some("e2"))
    );
    assert!(matches!(
        c.move_item("F2", "DEST", "b.txt").await,
        Err(GraphError::NameConflict)
    ));
}

#[tokio::test]
async fn a_ranged_download_asks_for_the_bytes_and_cuts_a_whole_answer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/me/drive/items/A/content"))
        .and(header("range", "bytes=10-14"))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(b"klmno".to_vec()))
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
    let server = MockServer::start().await;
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

#[tokio::test]
async fn upload_replace_rejects_empty_if_match_without_network_calls() {
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    assert!(!leaked, "the token must not be sent to the pre-authenticated session URL");
}

#[tokio::test]
async fn chunked_upload_replace_412_on_intermediate_chunk_deletes_session() {
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
    let server = MockServer::start().await;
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
