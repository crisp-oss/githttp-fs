// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! Integration tests for the file dates the read routes report through
//! `include_updated_at` / `include_created_at` (and the batch route's
//! `include` object), and for the `.dates.json` index that records them.
//!
//! A recorded date is the `committed_at` of the commit that made the change,
//! so every expectation here is read back from the commit list rather than
//! from the clock: two commits landing in the same second are then still
//! told apart by which commit they are, not by when the test ran.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::tests::harness::{author, TestServer};

const TENANT: &str = "/docs/acme";

/// The read route's `(updated_at, created_at)` for `path`, both asked for.
async fn file_dates(server: &TestServer, path: &str) -> (Value, Value) {
    let body = server
        .get(&format!(
            "{}/files/{}?include_updated_at=true&include_created_at=true",
            TENANT, path
        ))
        .await
        .expect_status(StatusCode::OK)
        .json();

    (body["updated_at"].clone(), body["created_at"].clone())
}

/// `committed_at` of the latest commit.
async fn head_date(server: &TestServer) -> Value {
    server
        .get(&format!("{}/commits?per_page=1", TENANT))
        .await
        .json()["commits"][0]["committed_at"]
        .clone()
}

/// The repository's HEAD tree, read directly — for asserting on the stored
/// index, which no route exposes.
fn head_tree_holds(server: &TestServer, path: &str) -> bool {
    let repo = git2::Repository::open(server.repo_path("docs", "acme")).expect("no repository");
    let tree = repo
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .tree()
        .unwrap();

    tree.get_path(std::path::Path::new(path)).is_ok()
}

#[tokio::test]
async fn dates_are_absent_unless_asked_for() {
    // API.md: "Each key is present only when its parameter is `true`, so a
    // response without them is unchanged."
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    let written = head_date(&server).await;

    for query in ["", "?include_updated_at=false&include_created_at=false"] {
        let body = server
            .get(&format!("{}/files/a.md{}", TENANT, query))
            .await
            .json();

        assert!(body.get("updated_at").is_none(), "{}", query);
        assert!(body.get("created_at").is_none(), "{}", query);
    }

    let updated = server
        .get(&format!("{}/files/a.md?include_updated_at=true", TENANT))
        .await
        .json();

    assert_eq!(updated["updated_at"], written);
    assert!(updated.get("created_at").is_none());

    let created = server
        .get(&format!("{}/files/a.md?include_created_at=true", TENANT))
        .await
        .json();

    assert_eq!(created["created_at"], written);
    assert!(created.get("updated_at").is_none());
}

#[tokio::test]
async fn dates_are_those_of_the_creating_and_the_last_changing_commit() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/a.md", "one").await;

    let created = head_date(&server).await;

    // A sibling's change must leave this file's dates alone.
    server.write_file(TENANT, "docs/b.md", "one").await;
    server.write_file(TENANT, "docs/a.md", "two").await;

    let updated = head_date(&server).await;

    server.write_file(TENANT, "docs/b.md", "two").await;

    assert_eq!(file_dates(&server, "docs/a.md").await, (updated, created));

    // An unchanged write commits nothing, so it records nothing either.
    let before = file_dates(&server, "docs/b.md").await;

    server.write_file(TENANT, "docs/b.md", "two").await;

    assert_eq!(file_dates(&server, "docs/b.md").await, before);
}

#[tokio::test]
async fn created_at_follows_file_and_folder_moves() {
    // API.md: "Moves are followed backward, so a file moved (or moved several
    // times, a folder move included) keeps the date it was first created
    // under its original path." The move itself is the latest change.
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    let created = head_date(&server).await;

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "first/a.md" }),
        )
        .await
        .expect_status(StatusCode::OK);

    server
        .post(
            &format!("{}/files/first/move", TENANT),
            json!({
                "author": author(),
                "destination": "second/nested",
                "allow_prefix_path_recurse": true
            }),
        )
        .await
        .expect_status(StatusCode::OK);

    let moved = head_date(&server).await;

    assert_eq!(
        file_dates(&server, "second/nested/a.md").await,
        (moved, created)
    );

    // Nothing is left behind where the file used to be.
    assert!(!head_tree_holds(&server, ".dates.json"));
    assert!(!head_tree_holds(&server, "first"));
}

#[tokio::test]
async fn a_file_created_again_dates_from_its_new_creation() {
    // API.md: "A file deleted and later created again at the same path dates
    // from that later creation."
    let server = TestServer::start().await;

    server.write_file(TENANT, "keep.md", "keep").await;
    server.write_file(TENANT, "b.md", "one").await;

    server
        .delete(
            &format!("{}/files/b.md", TENANT),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::OK);

    server.write_file(TENANT, "b.md", "again").await;

    let recreated = head_date(&server).await;

    assert_eq!(
        file_dates(&server, "b.md").await,
        (recreated.clone(), recreated)
    );
}

#[tokio::test]
async fn deleting_a_folder_last_file_leaves_no_index_behind() {
    // An emptied index is removed, so it never keeps a folder alive.
    let server = TestServer::start().await;

    server.write_file(TENANT, "keep.md", "keep").await;
    server.write_file(TENANT, "docs/only.md", "x").await;

    assert!(head_tree_holds(&server, "docs/.dates.json"));

    server
        .delete(
            &format!("{}/files/docs/only.md", TENANT),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::OK);

    assert!(!head_tree_holds(&server, "docs"));

    let listing = server.get(&format!("{}/files", TENANT)).await.json();
    let names: Vec<&str> = listing["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["name"].as_str().unwrap())
        .collect();

    assert_eq!(names, vec!["keep.md"]);
}

#[tokio::test]
async fn dates_never_recorded_read_as_null() {
    // A file committed without passing through this server (a store written
    // before the index existed) has no entry: its dates are unknown, so a
    // requested date is `null` rather than absent or guessed.
    use crate::tests::fixture::{at, commit_files_at};

    let server = TestServer::start().await;

    server.write_file(TENANT, "seed.md", "seed").await;

    commit_files_at(
        &server.repo_path("docs", "acme"),
        at("2020-01-01T00:00:00Z"),
        "add legacy",
        &[("legacy.md", b"old")],
    );

    let body = server
        .get(&format!(
            "{}/files/legacy.md?include_updated_at=true&include_created_at=true",
            TENANT
        ))
        .await
        .json();

    assert!(body["updated_at"].is_null());
    assert!(body["created_at"].is_null());
    assert!(body.get("updated_at").is_some() && body.get("created_at").is_some());

    // Its first change through the server records when that happened, but
    // the creation it never saw stays unknown.
    server.write_file(TENANT, "legacy.md", "new").await;

    let updated = head_date(&server).await;

    assert_eq!(
        file_dates(&server, "legacy.md").await,
        (updated, Value::Null)
    );
}

#[tokio::test]
async fn a_revert_stamps_its_own_changes_instead_of_restoring_old_dates() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    let created = head_date(&server).await;

    server.write_file(TENANT, "a.md", "two").await;

    let update_sha = server
        .get(&format!("{}/commits?per_page=1", TENANT))
        .await
        .json()["commits"][0]["sha"]
        .as_str()
        .unwrap()
        .to_string();

    server
        .post(
            &format!("{}/commits/{}/revert", TENANT, update_sha),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::OK);

    let reverted = head_date(&server).await;

    assert_eq!(
        server.read_file(TENANT, "a.md").await.as_deref(),
        Some("one")
    );
    assert_eq!(file_dates(&server, "a.md").await, (reverted, created));
}

#[tokio::test]
async fn the_dates_index_is_invisible_to_every_files_route_and_commit_view() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    assert!(head_tree_holds(&server, ".dates.json"));

    let listing = server
        .get(&format!("{}/files?include_hidden_files=true", TENANT))
        .await
        .json();

    assert_eq!(listing["files"].as_array().unwrap().len(), 1);

    let count = server
        .get(&format!("{}/count/files?include_hidden_files=true", TENANT))
        .await
        .json();

    assert_eq!(count["files"], 1);

    server
        .get(&format!("{}/files/.dates.json", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    server
        .head(&format!("{}/files/.dates.json", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    server
        .put(
            &format!("{}/files/.dates.json", TENANT),
            json!({ "author": author(), "content": "{}" }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": ".dates.json" }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    // The commit that wrote `a.md` also wrote the index; its detail and its
    // statistics report the file alone.
    let sha = server
        .get(&format!(
            "{}/commits?per_page=1&include_statistics=true",
            TENANT
        ))
        .await
        .json()["commits"][0]
        .clone();

    assert_eq!(sha["statistics"]["files_changed"], 1);

    let detail = server
        .get(&format!(
            "{}/commits/{}",
            TENANT,
            sha["sha"].as_str().unwrap()
        ))
        .await
        .json();

    let paths: Vec<&str> = detail["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();

    assert_eq!(paths, vec!["a.md"]);
    assert_eq!(detail["statistics"]["files_changed"], 1);
}

#[tokio::test]
async fn asking_for_dates_does_not_change_a_missing_file_answer() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    server
        .get(&format!(
            "{}/files/missing.md?include_updated_at=true&include_created_at=true",
            TENANT
        ))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    server
        .get(&format!("{}/files/a.md?include_created_at=yes", TENANT))
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

/// Asserts `keys` appear in this order in a raw JSON body — a parsed `Value`
/// sorts its keys, so the order can only be checked on the text.
fn assert_key_order(text: &str, keys: &[&str]) {
    let offsets: Vec<usize> = keys
        .iter()
        .map(|key| {
            text.find(&format!("\"{}\"", key))
                .unwrap_or_else(|| panic!("{} missing: {}", key, text))
        })
        .collect();

    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]), "{}", text);
}

#[tokio::test]
async fn dates_come_last_in_the_read_response() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    let text = server
        .get(&format!(
            "{}/files/a.md?include_updated_at=true&include_created_at=true",
            TENANT
        ))
        .await
        .text;

    assert_key_order(
        &text,
        &["path", "content", "position", "updated_at", "created_at"],
    );
}

#[tokio::test]
async fn a_batch_read_dates_every_found_file_like_the_single_read() {
    // API.md: the `include` booleans "carry the exact meaning of the single
    // read route's `include_updated_at` / `include_created_at` query
    // parameters", apply to every file found, and a `null` slot stays `null`.
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;
    server.write_file(TENANT, "docs/b.md", "one").await;
    server.write_file(TENANT, "a.md", "two").await;

    let body = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({
                "files": ["a.md", "missing.md", "docs/b.md"],
                "include": { "updated_at": true, "created_at": true }
            }),
        )
        .await
        .expect_status(StatusCode::OK)
        .json();

    let files = body["files"].as_array().expect("files is not an array");

    for (slot, path) in [(0, "a.md"), (2, "docs/b.md")] {
        let (updated, created) = file_dates(&server, path).await;

        assert_eq!(files[slot]["updated_at"], updated, "{}", path);
        assert_eq!(files[slot]["created_at"], created, "{}", path);
    }

    assert!(files[1].is_null());
}

#[tokio::test]
async fn a_batch_read_carries_only_the_dates_asked_for() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "one").await;

    let read = |include: Value| async move {
        let mut body = json!({ "files": ["a.md"] });

        if !include.is_null() {
            body["include"] = include;
        }

        body
    };

    let plain = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(Value::Null).await,
        )
        .await
        .json();

    assert!(plain["files"][0].get("updated_at").is_none());
    assert!(plain["files"][0].get("created_at").is_none());

    let updated = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "updated_at": true })).await,
        )
        .await
        .json();

    assert!(updated["files"][0]["updated_at"].is_string());
    assert!(updated["files"][0].get("created_at").is_none());

    let created = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "created_at": true })).await,
        )
        .await
        .json();

    assert!(created["files"][0]["created_at"].is_string());
    assert!(created["files"][0].get("updated_at").is_none());

    let text = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "updated_at": true, "created_at": true })).await,
        )
        .await
        .text;

    assert_key_order(&text, &["path", "content", "updated_at", "created_at"]);
}
