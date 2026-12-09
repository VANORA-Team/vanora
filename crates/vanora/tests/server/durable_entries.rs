//! Cursor pagination for the Durable conversation transcript and task list
//! HTTP routes.

use crate::common;

use std::net::{Ipv4Addr, SocketAddr};

use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use vanora::client::{RemoteDurableEntry, RemoteServerClient};
use vanora::runtime::storage::durable::{ROOT_CONVERSATION_ID, SignalDelivery};
use vanora::runtime::{SessionStore, ThinkingSelection};
use vanora::server::{DurableManager, SessionManager, WAIT_FOR_SIGNAL_TASK_KIND, serve};

const OWNER_TOKEN: &str = "loopback-only-durable-entries-test-token";

fn entry_ids(entries: &[RemoteDurableEntry]) -> Vec<i64> {
    entries.iter().map(|entry| entry.id).collect()
}

async fn raw_get(address: SocketAddr, path: &str) -> (u16, serde_json::Value) {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: {address}\r\nAuthorization: Bearer {OWNER_TOKEN}\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    let response = String::from_utf8(response).expect("HTTP response is UTF-8");
    let (headers, body) = response.split_once("\r\n\r\n").expect("response headers");
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .expect("response status")
        .parse::<u16>()
        .expect("numeric status");
    let body = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(body).expect("JSON response body")
    };
    (status, body)
}

#[tokio::test]
async fn durable_entry_pages_advance_by_cursor_and_reject_bad_arguments() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let durable =
        DurableManager::open(directory.path().join("durable.sqlite")).expect("open Durable");
    for index in 0..5 {
        let key = format!("key-{index}");
        let submitted = durable
            .submit(
                WAIT_FOR_SIGNAL_TASK_KIND,
                json!({ "signal": "go", "key": key }),
                false,
                false,
            )
            .expect("submit wait_for_signal");
        assert_eq!(
            durable
                .deliver_signal(submitted.task.id, "go", &key, 1, json!({ "index": index }))
                .expect("deliver signal"),
            SignalDelivery::Delivered
        );
    }
    durable.run_until_idle().await.expect("run Durable tasks");
    let expected: Vec<i64> = durable
        .entries(ROOT_CONVERSATION_ID)
        .expect("read seeded entries")
        .into_iter()
        .map(|entry| entry.id.get())
        .collect();
    assert_eq!(expected.len(), 5, "five signal entries");
    let mut id_order = expected.clone();
    id_order.sort_unstable();

    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        common::test_config(
            directory.path(),
            "test-model",
            ThinkingSelection::Unspecified,
        ),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let address = listener.local_addr().expect("server address");
    let url = format!("http://{address}");
    let server = tokio::spawn(serve(
        listener,
        sessions,
        durable,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));
    let client = RemoteServerClient::new(&url, OWNER_TOKEN).expect("owner client");
    let conversation_id = ROOT_CONVERSATION_ID.get();

    // The no-argument read keeps the original response shape and full list.
    let full = client
        .get_durable_conversation_entries(conversation_id)
        .await
        .expect("full read");
    assert_eq!(entry_ids(&full), expected);
    let (status, body) = raw_get(
        address,
        &format!("/v2/durable/conversations/{conversation_id}/entries"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(body.get("nextAfter").is_none(), "{body}");
    let legacy_ids = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["id"].as_i64().expect("entry ID"))
        .collect::<Vec<_>>();
    assert_eq!(legacy_ids, id_order);

    // First page, next page, exact boundary, and an empty last page.
    let first = client
        .get_durable_conversation_entries_page(conversation_id, None, Some(2))
        .await
        .expect("first page");
    assert_eq!(entry_ids(&first.entries), expected[0..2]);
    assert_eq!(first.next_after, Some(expected[1]));
    assert!(first.has_more());

    let second = client
        .get_durable_conversation_entries_page(conversation_id, first.next_after, Some(2))
        .await
        .expect("second page");
    assert_eq!(entry_ids(&second.entries), expected[2..4]);
    assert_eq!(second.next_after, Some(expected[3]));

    let boundary = client
        .get_durable_conversation_entries_page(conversation_id, Some(expected[2]), Some(2))
        .await
        .expect("exact boundary page");
    assert_eq!(entry_ids(&boundary.entries), expected[3..5]);
    assert_eq!(boundary.next_after, None);
    assert!(!boundary.has_more());

    let empty = client
        .get_durable_conversation_entries_page(conversation_id, Some(expected[4]), Some(2))
        .await
        .expect("empty last page");
    assert!(empty.entries.is_empty());
    assert_eq!(empty.next_after, None);
    assert!(!empty.has_more());

    // A limit alone starts at the beginning; a cursor alone uses the default
    // page size.
    let limit_only = client
        .get_durable_conversation_entries_page(conversation_id, None, Some(3))
        .await
        .expect("limit-only page");
    assert_eq!(entry_ids(&limit_only.entries), expected[0..3]);
    assert_eq!(limit_only.next_after, Some(expected[2]));

    let cursor_only = client
        .get_durable_conversation_entries_page(conversation_id, Some(expected[2]), None)
        .await
        .expect("cursor-only page");
    assert_eq!(entry_ids(&cursor_only.entries), expected[3..5]);
    assert_eq!(cursor_only.next_after, None);

    // The page response adds nextAfter only for paged reads.
    let (status, body) = raw_get(
        address,
        &format!("/v2/durable/conversations/{conversation_id}/entries?limit=2"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["nextAfter"], json!(id_order[1]));
    assert_eq!(body["entries"].as_array().expect("entries").len(), 2);

    // Invalid limits and anchors return a structured HTTP 400.
    for (query, code) in [
        ("limit=0", "durable_entries_invalid_limit"),
        ("limit=-1", "durable_entries_invalid_limit"),
        ("limit=abc", "durable_entries_invalid_limit"),
        ("limit=201", "durable_entries_invalid_limit"),
        ("after=0", "durable_entries_invalid_after"),
        ("after=abc", "durable_entries_invalid_after"),
    ] {
        let (status, body) = raw_get(
            address,
            &format!("/v2/durable/conversations/{conversation_id}/entries?{query}"),
        )
        .await;
        assert_eq!(status, 400, "{query}: {body}");
        assert_eq!(body["error"]["code"], json!(code), "{query}: {body}");
        assert_eq!(body["error"]["retryable"], json!(false));
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{query}: {body}"
        );
    }

    let unknown_anchor = expected[4] + 10_000;
    let (status, body) = raw_get(
        address,
        &format!(
            "/v2/durable/conversations/{conversation_id}/entries?after={unknown_anchor}&limit=2"
        ),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"]["code"], "durable_entries_unknown_after");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not an entry")),
        "{body}"
    );

    // Existing conversation-not-found behavior is unchanged.
    let (status, _) = raw_get(address, "/v2/durable/conversations/999999/entries?limit=2").await;
    assert_eq!(status, 404);

    // The task list keeps its unpaged shape and pages forward by task ID.
    let all_tasks = client.list_durable_tasks().await.expect("list tasks");
    let task_ids: Vec<i64> = all_tasks.iter().map(|task| task.id).collect();
    assert_eq!(task_ids.len(), 5, "five signal tasks");
    let (status, body) = raw_get(address, "/v2/durable/tasks").await;
    assert_eq!(status, 200);
    assert!(body.get("nextAfter").is_none(), "{body}");
    assert_eq!(body["tasks"].as_array().expect("tasks").len(), 5);

    let first_tasks = client
        .list_durable_tasks_page(None, Some(2))
        .await
        .expect("first task page");
    assert_eq!(
        first_tasks
            .tasks
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        task_ids[0..2]
    );
    assert_eq!(first_tasks.next_after, Some(task_ids[1]));
    let last_tasks = client
        .list_durable_tasks_page(first_tasks.next_after, Some(3))
        .await
        .expect("last task page");
    assert_eq!(
        last_tasks
            .tasks
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        task_ids[2..5]
    );
    assert_eq!(
        last_tasks.next_after, None,
        "a page ending at the last task"
    );

    for (query, code) in [
        ("limit=0", "durable_tasks_invalid_limit"),
        ("limit=201", "durable_tasks_invalid_limit"),
        ("after=0", "durable_tasks_invalid_after"),
        ("after=abc", "durable_tasks_invalid_after"),
    ] {
        let (status, body) = raw_get(address, &format!("/v2/durable/tasks?{query}")).await;
        assert_eq!(status, 400, "{query}: {body}");
        assert_eq!(body["error"]["code"], json!(code), "{query}: {body}");
    }

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn durable_tasks_route_applies_default_page_limit_when_unbounded() {
    let directory = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("test directory");
    let durable =
        DurableManager::open(directory.path().join("durable.sqlite")).expect("open Durable");
    for index in 0..55 {
        durable
            .submit(
                WAIT_FOR_SIGNAL_TASK_KIND,
                json!({ "signal": "go", "key": format!("bounded-{index}") }),
                false,
                false,
            )
            .expect("submit wait_for_signal");
    }

    let sessions = SessionManager::new(
        SessionStore::project(directory.path()),
        common::test_config(
            directory.path(),
            "test-model",
            ThinkingSelection::Unspecified,
        ),
    );
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind server");
    let address = listener.local_addr().expect("server address");
    let server = tokio::spawn(serve(
        listener,
        sessions,
        durable,
        OWNER_TOKEN.to_owned(),
        directory.path().join("grants.sqlite"),
    ));

    // Omitting limit/after must still enforce the default page cap (50) and
    // return a cursor for the remaining tasks.
    let (status, first_body) = raw_get(address, "/v2/durable/tasks").await;
    assert_eq!(status, 200);
    let first_tasks = first_body["tasks"].as_array().expect("tasks array");
    assert_eq!(first_tasks.len(), 50);
    let next_after = first_body["nextAfter"]
        .as_i64()
        .expect("nextAfter cursor for >50 tasks");
    assert_eq!(first_tasks.last().unwrap()["id"].as_i64(), Some(next_after));

    let (status, second_body) =
        raw_get(address, &format!("/v2/durable/tasks?after={next_after}")).await;
    assert_eq!(status, 200);
    let second_tasks = second_body["tasks"].as_array().expect("second page tasks");
    assert_eq!(second_tasks.len(), 5);
    assert!(second_body.get("nextAfter").is_none(), "{second_body}");

    let client = RemoteServerClient::new(&format!("http://{address}"), OWNER_TOKEN).unwrap();
    let all_tasks = client.list_durable_tasks().await.expect("list every page");
    assert_eq!(all_tasks.len(), 55);
    assert!(all_tasks.windows(2).all(|pair| pair[0].id < pair[1].id));

    server.abort();
    let _ = server.await;
}
