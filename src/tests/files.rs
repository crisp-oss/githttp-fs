// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! Integration tests for the `/files` routes: write, read, delete, move,
//! list, count, batch read, and existence.

use axum::http::StatusCode;
use serde_json::json;

use crate::tests::harness::{author, TestServer};

const TENANT: &str = "/docs/acme";

/// Leaf names of a listing level, in the order the server returned them.
fn names(nodes: &serde_json::Value) -> Vec<String> {
    nodes
        .as_array()
        .expect("listing level is not an array")
        .iter()
        .map(|node| node["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// The children of a named directory node in a listing level.
fn children<'a>(nodes: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    nodes
        .as_array()
        .expect("listing level is not an array")
        .iter()
        .find(|node| node["name"] == name)
        .unwrap_or_else(|| panic!("no directory named {} in {}", name, nodes))
        .get("children")
        .unwrap_or_else(|| panic!("{} has no children", name))
}

// --- Write and read ------------------------------------------------------

#[tokio::test]
async fn a_first_write_initialises_the_repository_and_reads_back() {
    // Repositories are auto-initialised on first write — no provisioning
    // step exists in the API.
    let server = TestServer::start().await;

    assert!(!server.repo_path("docs", "acme").exists());

    let sha = server.write_file(TENANT, "docs/intro.md", "# Hello").await;

    assert!(!sha.is_empty());
    assert!(server.repo_path("docs", "acme").join(".git").is_dir());

    let response = server.get(&format!("{}/files/docs/intro.md", TENANT)).await;

    response.expect_status(StatusCode::OK);

    assert_eq!(response.json()["path"], "docs/intro.md");
    assert_eq!(response.json()["content"], "# Hello");
    // No order index anywhere, so the file is unlisted.
    assert_eq!(response.json()["position"], -1);
}

#[tokio::test]
async fn content_round_trips_byte_for_byte() {
    let server = TestServer::start().await;

    let content =
        "---\ntitle: Ünicode ✓\n---\r\n\r\nline with trailing spaces   \nno final newline";

    server.write_file(TENANT, "a.md", content).await;

    assert_eq!(
        server.read_file(TENANT, "a.md").await.as_deref(),
        Some(content)
    );
}

#[tokio::test]
async fn rewriting_identical_content_is_a_no_op_that_returns_head() {
    // Documented: clients that blindly re-write unchanged files cannot
    // pollute history with empty commits.
    let server = TestServer::start().await;

    let first = server.write_file(TENANT, "a.md", "same").await;
    let second = server.write_file(TENANT, "a.md", "same").await;

    assert_eq!(first, second, "an unchanged write must not create a commit");

    let commits = server.get(&format!("{}/commits", TENANT)).await;

    // Only the initialisation commit and the one write.
    assert_eq!(
        commits.json()["commits"].as_array().unwrap().len(),
        2,
        "an unchanged write created a commit"
    );
}

#[tokio::test]
async fn updating_content_creates_a_new_commit() {
    let server = TestServer::start().await;

    let first = server.write_file(TENANT, "a.md", "one").await;
    let second = server.write_file(TENANT, "a.md", "two").await;

    assert_ne!(first, second);
    assert_eq!(
        server.read_file(TENANT, "a.md").await.as_deref(),
        Some("two")
    );
}

#[tokio::test]
async fn a_write_requires_an_author() {
    let server = TestServer::start().await;

    let response = server
        .put(
            &format!("{}/files/a.md", TENANT),
            json!({ "content": "no author" }),
        )
        .await;

    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn reading_a_missing_file_or_tenant_is_not_found() {
    let server = TestServer::start().await;

    server
        .get(&format!("{}/files/missing.md", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    server
        .get("/docs/no-such-tenant/files/a.md")
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_folder_path_is_not_a_file_on_the_read_route() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/intro.md", "x").await;

    server
        .get(&format!("{}/files/docs", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn path_traversal_is_refused_at_the_route() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "x").await;

    // Percent-encoded, because a URL parser resolves `..` segments on the
    // client side — these have to reach the server spelled as traversal.
    for path in [
        "%2E%2E%2Fescape.md",
        "docs%2F%2E%2E%2F%2E%2E%2Fescape.md",
        ".git/config",
        "docs%2F.git%2Fconfig",
    ] {
        let response = server
            .put(
                &format!("{}/files/{}", TENANT, path),
                json!({ "author": author(), "content": "x" }),
            )
            .await;

        assert_eq!(
            response.status,
            StatusCode::BAD_REQUEST,
            "traversal accepted: {}",
            path
        );
    }
}

#[tokio::test]
async fn an_invalid_tenant_id_is_refused_before_anything_is_touched() {
    let server = TestServer::start().await;

    let response = server.get("/docs/bad..tenant/files/a.md").await;

    response.expect_status(StatusCode::BAD_REQUEST);

    assert!(response.error_message().contains("invalid tenant"));
}

#[tokio::test]
async fn the_extension_whitelist_applies_to_writes_and_move_destinations() {
    let server = TestServer::builder()
        .allowed_extensions(&["md", "mdx"])
        .start()
        .await;

    server.write_file(TENANT, "a.md", "x").await;

    server
        .put(
            &format!("{}/files/a.txt", TENANT),
            json!({ "author": author(), "content": "x" }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    // A move destination is checked; the source is not, so files written
    // before a whitelist was configured stay movable.
    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "b.txt" }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "b.mdx" }),
        )
        .await
        .expect_status(StatusCode::OK);
}

// --- Existence check -----------------------------------------------------

#[tokio::test]
async fn head_answers_existence_without_a_body() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/intro.md", "x").await;

    let response = server
        .head(&format!("{}/files/docs/intro.md", TENANT))
        .await;

    response.expect_status(StatusCode::OK);

    assert!(response.text.is_empty(), "HEAD must carry no body");

    server
        .head(&format!("{}/files/docs/missing.md", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn check_prefix_path_widens_existence_to_folders() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/guides/intro.md", "x").await;

    // Without the flag, a folder is simply "not a file".
    server
        .head(&format!("{}/files/docs/guides", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    server
        .head(&format!(
            "{}/files/docs/guides?check_prefix_path=true",
            TENANT
        ))
        .await
        .expect_status(StatusCode::OK);

    // With the parameter on, a trailing slash is tolerated.
    server
        .head(&format!(
            "{}/files/docs/guides/?check_prefix_path=true",
            TENANT
        ))
        .await
        .expect_status(StatusCode::OK);

    server
        .head(&format!(
            "{}/files/docs/nope?check_prefix_path=true",
            TENANT
        ))
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

// --- Delete and move -----------------------------------------------------

#[tokio::test]
async fn deleting_a_file_removes_it() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "x").await;

    server
        .delete(
            &format!("{}/files/a.md", TENANT),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::OK);

    assert!(server.read_file(TENANT, "a.md").await.is_none());

    // Deleting it again is a 404 rather than a silent success.
    server
        .delete(
            &format!("{}/files/a.md", TENANT),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn moving_a_file_relocates_its_content() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/old.md", "# Hello").await;

    server
        .post(
            &format!("{}/files/docs/old.md/move", TENANT),
            json!({ "author": author(), "destination": "docs/new.md" }),
        )
        .await
        .expect_status(StatusCode::OK);

    assert!(server.read_file(TENANT, "docs/old.md").await.is_none());
    assert_eq!(
        server.read_file(TENANT, "docs/new.md").await.as_deref(),
        Some("# Hello")
    );
}

#[tokio::test]
async fn post_dispatches_on_the_url_suffix_never_on_the_body() {
    // Documented: the suffix — never the body's shape — decides which
    // operation runs, so a mistyped field cannot silently turn one into
    // the other.
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "x").await;

    let response = server
        .post(
            &format!("{}/files/a.md", TENANT),
            json!({ "author": author(), "destination": "b.md" }),
        )
        .await;

    response.expect_status(StatusCode::BAD_REQUEST);

    server
        .post(
            &format!("{}/files/a.md/unknown", TENANT),
            json!({ "author": author(), "destination": "b.md" }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

// --- Listing -------------------------------------------------------------

/// Writes a small tree used by several listing tests.
async fn seed_tree(server: &TestServer) {
    for path in [
        "README.md",
        "docs/intro.md",
        "docs/guides/advanced.md",
        "docs/guides/basics.md",
        "notes/todo.md",
        ".hidden/secret.md",
        ".dotfile.md",
    ] {
        server.write_file(TENANT, path, "x").await;
    }
}

#[tokio::test]
async fn listing_sorts_directories_before_files_then_alphabetically() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let response = server.get(&format!("{}/files", TENANT)).await;

    response.expect_status(StatusCode::OK);

    let body = response.json();

    assert_eq!(body["page"], 1);
    assert_eq!(body["per_page"], 100);
    assert_eq!(body["has_more"], false);

    // Hidden entries are excluded by default, so neither `.hidden/` nor
    // `.dotfile.md` shows.
    assert_eq!(names(&body["files"]), vec!["docs", "notes", "README.md"]);

    assert_eq!(
        names(children(&body["files"], "docs")),
        vec!["guides", "intro.md"]
    );
}

#[tokio::test]
async fn include_hidden_files_reveals_dot_entries_and_their_subtrees() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!("{}/files?include_hidden_files=true", TENANT))
        .await
        .json();

    assert_eq!(
        names(&body["files"]),
        vec![".hidden", "docs", "notes", ".dotfile.md", "README.md"]
    );

    assert_eq!(
        names(children(&body["files"], ".hidden")),
        vec!["secret.md"]
    );
}

#[tokio::test]
async fn prefix_path_scopes_the_listing_to_a_subdirectory() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!("{}/files?prefix_path=/docs", TENANT))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["guides", "intro.md"]);

    // A non-existent folder is an empty tree, not an error.
    let empty = server
        .get(&format!("{}/files?prefix_path=/nope", TENANT))
        .await
        .json();

    assert_eq!(names(&empty["files"]), Vec::<String>::new());

    // A hidden folder named explicitly lists its contents — the hidden
    // filter applies to entry names, not to prefix_path resolution.
    let hidden = server
        .get(&format!("{}/files?prefix_path=/.hidden", TENANT))
        .await
        .json();

    assert_eq!(names(&hidden["files"]), vec!["secret.md"]);
}

#[tokio::test]
async fn prefix_path_rejects_traversal() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    for prefix in ["/../etc", "/docs/../..", "/.git"] {
        server
            .get(&format!("{}/files?prefix_path={}", TENANT, prefix))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn maximum_depth_bounds_the_listing_and_leaves_childless_stubs() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!("{}/files?maximum_depth=1", TENANT))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs", "notes", "README.md"]);

    // Directories deeper than the limit appear as stubs with no children.
    assert_eq!(
        children(&body["files"], "docs").as_array().unwrap().len(),
        0
    );

    server
        .get(&format!("{}/files?maximum_depth=0", TENANT))
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn pagination_windows_over_root_level_entries() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let first = server
        .get(&format!("{}/files?page=1&per_page=2", TENANT))
        .await
        .json();

    assert_eq!(names(&first["files"]), vec!["docs", "notes"]);
    assert_eq!(first["has_more"], true);

    let second = server
        .get(&format!("{}/files?page=2&per_page=2", TENANT))
        .await
        .json();

    assert_eq!(names(&second["files"]), vec!["README.md"]);
    assert_eq!(second["has_more"], false);
}

#[tokio::test]
async fn file_name_starts_with_matches_leaf_names_case_insensitively() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!("{}/files?file_name_starts_with=Intro", TENANT))
        .await
        .json();

    // The match is nested, so its ancestor directory is present purely as
    // structure — and a directory holding no match is pruned entirely.
    assert_eq!(names(&body["files"]), vec!["docs"]);
    assert_eq!(names(children(&body["files"], "docs")), vec!["intro.md"]);
}

#[tokio::test]
async fn file_name_starts_with_accepts_an_array_of_prefixes() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=%5B%22intro%22%2C%20%22readme%22%5D",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs", "README.md"]);
}

#[tokio::test]
async fn a_matched_directory_brings_its_whole_subtree() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!("{}/files?file_name_starts_with=guid", TENANT))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs"]);

    // Every descendant shows, whether or not its own name matches.
    assert_eq!(
        names(children(children(&body["files"], "docs"), "guides")),
        vec!["advanced.md", "basics.md"]
    );
}

#[tokio::test]
async fn file_name_starts_with_rejects_empty_and_malformed_values() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    for value in ["", "%5B%5D", "%5B%22%22%5D", "%5B1%5D", "%5B"] {
        server
            .get(&format!("{}/files?file_name_starts_with={}", TENANT, value))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

// --- Exact-path selection ------------------------------------------------

/// URL-encodes a JSON array of paths for the `file_paths` query parameter, so
/// the tests below read as the paths they select rather than as percent escapes.
fn file_paths_query(paths: &[&str]) -> String {
    let json = serde_json::to_string(paths).expect("paths are serialisable");

    json.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (byte as char).to_string()
            }
            other => format!("%{:02X}", other),
        })
        .collect()
}

#[tokio::test]
async fn file_paths_selects_exactly_the_named_paths_and_skips_missing_ones() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?file_paths={}",
            TENANT,
            file_paths_query(&["docs/intro.md", "nowhere.md", "README.md"])
        ))
        .await
        .json();

    // Documented: "a path HEAD does not hold is left out of the result rather
    // than erroring" — so `nowhere.md` costs the request nothing.
    assert_eq!(names(&body["files"]), vec!["docs", "README.md"]);

    // A named file is a leaf, its ancestor directory present purely as the
    // structure leading to it — the same shape `file_name_starts_with` returns.
    assert_eq!(names(children(&body["files"], "docs")), vec!["intro.md"]);

    // Naming nothing that exists is an empty listing, not a 404.
    let empty = server
        .get(&format!(
            "{}/files?file_paths={}",
            TENANT,
            file_paths_query(&["nowhere.md"])
        ))
        .await;

    empty.expect_status(StatusCode::OK);

    assert_eq!(names(&empty.json()["files"]), Vec::<String>::new());
}

#[tokio::test]
async fn file_paths_accepts_a_bare_path_and_tolerates_a_trailing_slash() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    // The bare-string spelling, exactly as `file_name_starts_with` accepts one.
    let bare = server
        .get(&format!("{}/files?file_paths=README.md", TENANT))
        .await
        .json();

    assert_eq!(names(&bare["files"]), vec!["README.md"]);

    // A folder spelled with a trailing slash is the same folder.
    let folder = server
        .get(&format!(
            "{}/files?file_paths={}",
            TENANT,
            file_paths_query(&["notes/"])
        ))
        .await
        .json();

    assert_eq!(names(&folder["files"]), vec!["notes"]);
    assert_eq!(names(children(&folder["files"], "notes")), vec!["todo.md"]);
}

#[tokio::test]
async fn file_paths_are_relative_to_prefix_path() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?prefix_path=/docs&file_paths={}",
            TENANT,
            file_paths_query(&["intro.md", "guides/basics.md"])
        ))
        .await
        .json();

    // Paths are spelled against the listing root, and reported against it.
    assert_eq!(names(&body["files"]), vec!["guides", "intro.md"]);
    assert_eq!(names(children(&body["files"], "guides")), vec!["basics.md"]);

    // A path spelled from the repository root therefore selects nothing under
    // a prefix.
    let root_spelling = server
        .get(&format!(
            "{}/files?prefix_path=/docs&file_paths={}",
            TENANT,
            file_paths_query(&["docs/intro.md"])
        ))
        .await
        .json();

    assert_eq!(names(&root_spelling["files"]), Vec::<String>::new());
}

#[tokio::test]
async fn a_named_directory_brings_its_whole_subtree() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?file_paths={}",
            TENANT,
            file_paths_query(&["docs/guides"])
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs"]);

    // Every descendant shows, exactly as a name-matched directory expands.
    assert_eq!(
        names(children(children(&body["files"], "docs"), "guides")),
        vec!["advanced.md", "basics.md"]
    );
}

#[tokio::test]
async fn file_paths_excludes_hidden_paths_unless_they_are_asked_for() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    // Hidden entries are gated by path, not just by leaf name: naming a file
    // inside a hidden directory is not a way around the flag.
    let hidden = server
        .get(&format!(
            "{}/files?file_paths={}",
            TENANT,
            file_paths_query(&[".dotfile.md", ".hidden/secret.md"])
        ))
        .await
        .json();

    assert_eq!(names(&hidden["files"]), Vec::<String>::new());

    let shown = server
        .get(&format!(
            "{}/files?include_hidden_files=true&file_paths={}",
            TENANT,
            file_paths_query(&[".dotfile.md", ".hidden/secret.md"])
        ))
        .await
        .json();

    assert_eq!(names(&shown["files"]), vec![".hidden", ".dotfile.md"]);
    assert_eq!(
        names(children(&shown["files"], ".hidden")),
        vec!["secret.md"]
    );
}

#[tokio::test]
async fn file_paths_never_selects_an_order_index() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    server
        .put(
            &format!("{}/order", TENANT),
            json!({ "author": author(), "order": ["README.md", "docs/"] }),
        )
        .await
        .expect_status(StatusCode::OK);

    // Documented: the order index "is invisible to every `/files` route",
    // whatever `include_hidden_files` says — so it is not selectable by path
    // either.
    let body = server
        .get(&format!(
            "{}/files?include_hidden_files=true&file_paths={}",
            TENANT,
            file_paths_query(&[".order.json"])
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), Vec::<String>::new());
}

#[tokio::test]
async fn file_paths_is_bounded_by_maximum_depth() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    // A named path deeper than the limit is not returned at all — a name
    // search would never have walked to it either.
    let bounded = server
        .get(&format!(
            "{}/files?maximum_depth=1&file_paths={}",
            TENANT,
            file_paths_query(&["README.md", "docs/intro.md"])
        ))
        .await
        .json();

    assert_eq!(names(&bounded["files"]), vec!["README.md"]);

    // A named directory sitting *at* the limit renders as a childless stub,
    // exactly as the plain listing stubs it.
    let stub = server
        .get(&format!(
            "{}/files?maximum_depth=1&file_paths={}",
            TENANT,
            file_paths_query(&["docs"])
        ))
        .await
        .json();

    assert_eq!(names(&stub["files"]), vec!["docs"]);
    assert_eq!(
        children(&stub["files"], "docs").as_array().unwrap().len(),
        0
    );

    // One level further down, the expansion is itself depth-bounded.
    let nested = server
        .get(&format!(
            "{}/files?maximum_depth=2&file_paths={}",
            TENANT,
            file_paths_query(&["docs"])
        ))
        .await
        .json();

    assert_eq!(
        names(children(&nested["files"], "docs")),
        vec!["guides", "intro.md"]
    );
    assert_eq!(
        children(children(&nested["files"], "docs"), "guides")
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn a_date_window_intersects_an_exact_path_selection() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let query = format!(
        "file_paths={}&include_date_from=2000-01-01T00:00:00Z",
        file_paths_query(&["docs/intro.md"])
    );

    let kept = server
        .get(&format!("{}/files?{}", TENANT, query))
        .await
        .json();

    assert_eq!(names(&kept["files"]), vec!["docs"]);

    let dropped = server
        .get(&format!(
            "{}/files?{}&include_date_to=2001-01-01T00:00:00Z",
            TENANT, query
        ))
        .await
        .json();

    assert_eq!(names(&dropped["files"]), Vec::<String>::new());
}

#[tokio::test]
async fn file_paths_and_file_name_starts_with_must_not_be_combined() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    // Two selections over the same tree: one request carries at most one, so a
    // caller cannot be left guessing which one shaped an empty result.
    server
        .get(&format!(
            "{}/files?file_name_starts_with=intro&file_paths={}",
            TENANT,
            file_paths_query(&["README.md"])
        ))
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn file_paths_rejects_empty_and_unsafe_values() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    for value in [
        // An empty value, an empty array, and an empty path.
        "",
        "%5B%5D",
        "%5B%22%22%5D",
        // Malformed array spellings.
        "%5B1%5D",
        "%5B",
        // Paths are sanitised exactly as the read route's `*path` is.
        "docs/../../etc/passwd",
        "%5B%22..%2Fetc%22%5D",
    ] {
        server
            .get(&format!("{}/files?file_paths={}", TENANT, value))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn date_bounds_are_validated_strictly() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    for query in [
        "include_date_from=2026-06-16",
        "include_date_from=nonsense",
        "include_date_to=2026-13-01T00:00:00Z",
        // Equal bounds select nothing, so they are a 400 rather than an
        // empty listing.
        "include_date_from=2026-06-16T10:00:00Z&include_date_to=2026-06-16T10:00:00Z",
        // `from` must be strictly before `to`.
        "include_date_from=2026-06-17T10:00:00Z&include_date_to=2026-06-16T10:00:00Z",
        "include_date_type=whenever",
    ] {
        server
            .get(&format!("{}/files?{}", TENANT, query))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_date_window_around_now_keeps_every_file() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?include_date_from=2000-01-01T00:00:00Z&include_date_to=2999-01-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs", "notes", "README.md"]);

    // A window entirely in the past keeps nothing, and directories left
    // holding no surviving file are pruned rather than shown as stubs.
    let empty = body_of_past_window(&server).await;

    assert_eq!(names(&empty["files"]), Vec::<String>::new());
}

async fn body_of_past_window(server: &TestServer) -> serde_json::Value {
    server
        .get(&format!(
            "{}/files?include_date_from=2000-01-01T00:00:00Z&include_date_to=2001-01-01T00:00:00Z",
            TENANT
        ))
        .await
        .json()
}

// --- Count ---------------------------------------------------------------

#[tokio::test]
async fn counting_walks_the_same_tree_as_the_listing() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server.get(&format!("{}/count/files", TENANT)).await.json();

    // Visible files: README.md, docs/intro.md, docs/guides/{advanced,basics}.md,
    // notes/todo.md. Visible directories: docs, docs/guides, notes.
    assert_eq!(body["files"], 5);
    assert_eq!(body["directories"], 3);

    let with_hidden = server
        .get(&format!("{}/count/files?include_hidden_files=true", TENANT))
        .await
        .json();

    assert_eq!(with_hidden["files"], 7);
    assert_eq!(with_hidden["directories"], 4);
}

#[tokio::test]
async fn counting_honours_prefix_path_and_maximum_depth() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let scoped = server
        .get(&format!("{}/count/files?prefix_path=/docs", TENANT))
        .await
        .json();

    assert_eq!(scoped["files"], 3);
    assert_eq!(scoped["directories"], 1);

    // A directory sitting at the depth limit is counted — it exists at a
    // visible level — but its contents are not.
    let bounded = server
        .get(&format!(
            "{}/count/files?prefix_path=/docs&maximum_depth=1",
            TENANT
        ))
        .await
        .json();

    assert_eq!(bounded["files"], 1);
    assert_eq!(bounded["directories"], 1);

    server
        .get(&format!("{}/count/files?maximum_depth=0", TENANT))
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn restrict_file_extensions_narrows_files_but_never_directories() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/intro.md", "x").await;
    server.write_file(TENANT, "docs/page.mdx", "x").await;
    server.write_file(TENANT, "docs/notes.txt", "x").await;
    server.write_file(TENANT, "docs/LICENSE", "x").await;

    let body = server
        .get(&format!(
            "{}/count/files?restrict_file_extensions=%5B%22md%22%5D",
            TENANT
        ))
        .await
        .json();

    assert_eq!(body["files"], 1);
    assert_eq!(body["directories"], 1);

    // Leading dots are trimmed and matching is case-insensitive.
    let both = server
        .get(&format!(
            "{}/count/files?restrict_file_extensions=%5B%22.MD%22%2C%22mdx%22%5D",
            TENANT
        ))
        .await
        .json();

    assert_eq!(both["files"], 2);

    for value in ["%5B%5D", "%22md%22", "%5B%22%22%5D"] {
        server
            .get(&format!(
                "{}/count/files?restrict_file_extensions={}",
                TENANT, value
            ))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

// --- Seeked reads --------------------------------------------------------

#[tokio::test]
async fn a_seeked_read_narrows_content_to_the_window() {
    let server = TestServer::start().await;

    server
        .write_file(TENANT, "a.md", "---\ntitle: Hello\n---\n# Heading\nBody\n")
        .await;

    let body = server
        .get(&format!(
            "{}/files/a.md?seek_from_line_starts_with=%5B%22---%22%5D\
             &seek_to_line_starts_with=%24seek_from_line_starts_with",
            TENANT
        ))
        .await
        .json();

    assert_eq!(body["content"], "---\ntitle: Hello\n---\n");
    // The response shape is unchanged — only `content` narrows.
    assert_eq!(body["path"], "a.md");
}

#[tokio::test]
async fn a_seek_that_matches_nothing_is_an_empty_body_not_an_error() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "# Heading\n").await;

    let response = server
        .get(&format!(
            "{}/files/a.md?seek_from_line_starts_with=%5B%22@@@%22%5D",
            TENANT
        ))
        .await;

    response.expect_status(StatusCode::OK);

    assert_eq!(response.json()["content"], "");
}

#[tokio::test]
async fn malformed_seek_parameters_are_rejected() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "x\n").await;

    for query in [
        "seek_from_line_starts_with=---",
        "seek_from_line_starts_with=%5B%5D",
        "seek_lines_maximum=0",
        "seek_to_line_starts_with=%24seek_from_line_starts_with",
    ] {
        server
            .get(&format!("{}/files/a.md?{}", TENANT, query))
            .await
            .expect_status(StatusCode::BAD_REQUEST);
    }
}

// --- Batch read ----------------------------------------------------------

#[tokio::test]
async fn a_batch_read_is_index_aligned_with_its_request() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "# A").await;
    server.write_file(TENANT, "docs/b.md", "# B").await;

    let response = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["a.md", "missing.md", "docs/b.md"] }),
        )
        .await;

    response.expect_status(StatusCode::OK);

    let files = response.json()["files"].clone();

    assert_eq!(files[0]["path"], "a.md");
    assert_eq!(files[0]["content"], "# A");
    // `null` strictly means "not found".
    assert!(files[1].is_null());
    assert_eq!(files[2]["path"], "docs/b.md");

    // No `position` field: a batch spans arbitrary directories, so ordering
    // information would cost one index read per distinct parent.
    assert!(files[0].get("position").is_none());
}

#[tokio::test]
async fn a_folder_reads_as_null_in_a_batch() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "docs/b.md", "# B").await;

    let body = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["docs"] }),
        )
        .await
        .json();

    assert!(body["files"][0].is_null());
}

#[tokio::test]
async fn an_entry_seek_replaces_the_request_level_one_entirely() {
    // Documented: no field-by-field merge.
    let server = TestServer::start().await;

    let content = "---\ntitle: T\n---\nbody\nmore\n";

    server.write_file(TENANT, "a.md", content).await;
    server.write_file(TENANT, "b.md", content).await;

    let body = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({
                "files": ["a.md", { "path": "b.md", "seek": { "lines_maximum": 2 } }],
                "seek": {
                    "from_line_starts_with": ["---"],
                    "to_line_starts_with": "$seek_from_line_starts_with"
                }
            }),
        )
        .await
        .json();

    assert_eq!(body["files"][0]["content"], "---\ntitle: T\n---\n");
    // The entry seek carries no from/to filters even though the shared one
    // sets them, so the window starts at line 0.
    assert_eq!(body["files"][1]["content"], "---\ntitle: T\n");
}

#[tokio::test]
async fn a_batch_is_validated_before_the_repository_is_touched() {
    let server = TestServer::builder()
        .batch_read_maximum_files(2)
        .start()
        .await;

    server.write_file(TENANT, "a.md", "# A").await;

    // Over the cap.
    server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["a.md", "b.md", "c.md"] }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    // Empty list.
    server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": [] }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);

    // Duplicate after sanitisation — `/a.md` and `a.md` are one path.
    let duplicate = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["a.md", "/a.md"] }),
        )
        .await;

    duplicate.expect_status(StatusCode::BAD_REQUEST);

    // Invalid path.
    server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["../escape.md"] }),
        )
        .await
        .expect_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_batch_read_on_a_missing_tenant_is_not_found() {
    let server = TestServer::start().await;

    server
        .post(
            "/docs/no-such-tenant/batch/files/read",
            json!({ "files": ["a.md"] }),
        )
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

// --- Tenant deletion -----------------------------------------------------

#[tokio::test]
async fn deleting_a_tenant_removes_the_whole_repository() {
    let server = TestServer::start().await;

    server.write_file(TENANT, "a.md", "x").await;

    assert!(server.repo_path("docs", "acme").exists());

    server
        .request(reqwest::Method::DELETE, TENANT, None, true)
        .await
        .expect_status(StatusCode::OK);

    assert!(!server.repo_path("docs", "acme").exists());

    server
        .get(&format!("{}/files/a.md", TENANT))
        .await
        .expect_status(StatusCode::NOT_FOUND);

    // Deleting it again is a 404.
    server
        .request(reqwest::Method::DELETE, TENANT, None, true)
        .await
        .expect_status(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_directory_holding_no_commit_reads_as_no_tenant() {
    // A store can hold a tenant directory that is not a repository yet (an
    // operator removed `.git` by hand) or a repository with no commit (a
    // replica's first import interrupted by an older build). Neither holds
    // anything a caller could read, so neither is a server error.
    let server = TestServer::start().await;

    std::fs::create_dir_all(server.repo_path("docs", "empty")).unwrap();
    git2::Repository::init(server.repo_path("docs", "unborn")).unwrap();

    for tenant in ["/docs/empty", "/docs/unborn"] {
        server
            .get(&format!("{}/files/a.md", tenant))
            .await
            .expect_status(StatusCode::NOT_FOUND);

        server
            .get(&format!("{}/files", tenant))
            .await
            .expect_status(StatusCode::NOT_FOUND);

        server
            .get(&format!("{}/commits", tenant))
            .await
            .expect_status(StatusCode::NOT_FOUND);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tenant_being_created_or_deleted_never_reads_as_a_server_error() {
    // Reads never take the tenant write lock, so a read racing a tenant's
    // creation or deletion must find either no tenant or a whole one —
    // never a directory half-way to being a repository.
    let server = TestServer::start().await;

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let reader = {
        let stop = stop.clone();
        let client = reqwest::Client::new();
        let url = format!("{}{}/files/a.md", server.base_url, TENANT);
        let api_key = server.api_key.clone();

        tokio::spawn(async move {
            let mut unexpected = Vec::new();
            let mut reads = 0_usize;

            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let response = client
                    .get(&url)
                    .bearer_auth(&api_key)
                    .send()
                    .await
                    .expect("read failed");

                reads += 1;

                let status = response.status();

                if status != StatusCode::OK && status != StatusCode::NOT_FOUND {
                    unexpected.push(format!(
                        "{}: {}",
                        status,
                        response.text().await.unwrap_or_default()
                    ));
                }
            }

            (reads, unexpected)
        })
    };

    for _ in 0..25 {
        server.write_file(TENANT, "a.md", "x").await;

        server
            .request(reqwest::Method::DELETE, TENANT, None, true)
            .await
            .expect_status(StatusCode::OK);
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);

    let (reads, unexpected) = reader.await.expect("reader panicked");

    assert!(reads > 0, "the reader never ran");
    assert!(unexpected.is_empty(), "unexpected reads: {:?}", unexpected);

    // Nothing of the staging it went through is left beside the tenants.
    let leftovers: Vec<_> = std::fs::read_dir(server.repos_path.join("docs"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();

    assert!(leftovers.is_empty(), "left behind: {:?}", leftovers);
}

#[tokio::test]
async fn two_collections_holding_the_same_tenant_id_are_separate_repositories() {
    // `collection_id` and `tenant_id` together are the repository identity —
    // this is why a hook receiver must key on both.
    let server = TestServer::start().await;

    server.write_file("/docs/acme", "a.md", "docs copy").await;
    server.write_file("/blog/acme", "a.md", "blog copy").await;

    assert_eq!(
        server.read_file("/docs/acme", "a.md").await.as_deref(),
        Some("docs copy")
    );
    assert_eq!(
        server.read_file("/blog/acme", "a.md").await.as_deref(),
        Some("blog copy")
    );

    server
        .request(reqwest::Method::DELETE, "/docs/acme", None, true)
        .await
        .expect_status(StatusCode::OK);

    assert!(server.read_file("/blog/acme", "a.md").await.is_some());
}

// --- Date-range filtering ------------------------------------------------

/// Builds a repository whose files have distinct, widely separated git
/// dates — which no sequence of API calls can produce, since every write is
/// stamped `now`.
///
/// The resulting dates:
///
/// | file     | created    | updated    |
/// |----------|------------|------------|
/// | `a.md`   | 2020-01-01 | 2022-01-01 |
/// | `b.md`   | 2021-01-01 | 2021-01-01 |
async fn seed_dated_tree(server: &TestServer) {
    use crate::tests::fixture::{at, commit_files_at};

    // One ordinary write so the repository exists with its root commit.
    server.write_file(TENANT, "seed.md", "seed").await;

    let repo = server.repo_path("docs", "acme");

    commit_files_at(
        &repo,
        at("2020-01-01T00:00:00Z"),
        "add a",
        &[("a.md", b"one")],
    );
    commit_files_at(
        &repo,
        at("2021-01-01T00:00:00Z"),
        "add b",
        &[("b.md", b"one")],
    );
    commit_files_at(
        &repo,
        at("2022-01-01T00:00:00Z"),
        "edit a",
        &[("a.md", b"two")],
    );
}

#[tokio::test]
async fn the_date_window_is_half_open_on_the_updated_date_by_default() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    // `updated` is the most recent commit that touched the file.
    let body = server
        .get(&format!(
            "{}/files?include_date_from=2021-06-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    // a.md was last touched in 2022, and the seed file is stamped now —
    // both are after the bound. b.md's last touch (2021-01) is not.
    assert_eq!(names(&body["files"]), vec!["a.md", "seed.md"]);

    let body = server
        .get(&format!(
            "{}/files?include_date_to=2021-06-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    // b.md (2021-01) is in; a.md (2022) is out; the seed file is stamped now
    // and so is out too.
    assert_eq!(names(&body["files"]), vec!["b.md"]);
}

#[tokio::test]
async fn include_date_type_created_selects_a_different_set_from_the_same_window() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    // Same bound, different date: by `created`, a.md belongs to 2020 rather
    // than to 2022, so it falls inside a window that excludes it by
    // `updated`.
    let body = server
        .get(&format!(
            "{}/files?include_date_to=2021-06-01T00:00:00Z&include_date_type=created",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["a.md", "b.md"]);
}

#[tokio::test]
async fn a_date_filter_prunes_directories_left_holding_nothing() {
    use crate::tests::fixture::{at, commit_files_at};

    let server = TestServer::start().await;

    server.write_file(TENANT, "seed.md", "seed").await;

    let repo = server.repo_path("docs", "acme");

    commit_files_at(
        &repo,
        at("2020-01-01T00:00:00Z"),
        "old",
        &[("old/a.md", b"x")],
    );
    commit_files_at(
        &repo,
        at("2022-01-01T00:00:00Z"),
        "new",
        &[("new/b.md", b"x")],
    );

    let body = server
        .get(&format!(
            "{}/files?include_date_from=2021-01-01T00:00:00Z&include_date_to=2023-01-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    // Directories survive only as the structure leading to a surviving file.
    assert_eq!(names(&body["files"]), vec!["new"]);
    assert_eq!(names(children(&body["files"], "new")), vec!["b.md"]);
}

#[tokio::test]
async fn a_depth_limited_date_filter_keeps_the_directories_holding_a_match() {
    use crate::tests::fixture::{at, commit_files_at};

    let server = TestServer::start().await;

    server.write_file(TENANT, "seed.md", "seed").await;

    let repo = server.repo_path("docs", "acme");

    commit_files_at(
        &repo,
        at("2020-01-01T00:00:00Z"),
        "old",
        &[("old/deep/a.md", b"x")],
    );
    commit_files_at(
        &repo,
        at("2022-01-01T00:00:00Z"),
        "new",
        &[("new/deep/b.md", b"x")],
    );

    let body = server
        .get(&format!(
            "{}/files?maximum_depth=1&include_date_from=2021-01-01T00:00:00Z&include_date_to=2023-01-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    // "`maximum_depth` bounds what is *returned* rather than what is looked
    // at: a directory sitting at the limit comes back as the same childless
    // stub the plain listing returns, but only when the subtree below it holds
    // an in-window file." Both directories hold their file below the limit;
    // only `new`'s is inside the window, and `seed.md` is stamped now.
    assert_eq!(names(&body["files"]), vec!["new"]);
    assert_eq!(children(&body["files"], "new").as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn a_date_filter_intersects_with_a_name_search() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    // A file must match both the name prefix and the date window.
    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=a&include_date_to=2021-06-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), Vec::<String>::new());

    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=b&include_date_to=2021-06-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["b.md"]);
}

#[tokio::test]
async fn a_name_matched_directory_at_the_depth_limit_still_needs_an_in_window_file() {
    use crate::tests::fixture::{at, commit_files_at};

    let server = TestServer::start().await;

    let repo = server.repo_path("docs", "acme");

    server.write_file(TENANT, "seed.md", "seed").await;

    commit_files_at(
        &repo,
        at("2020-01-01T00:00:00Z"),
        "old",
        &[("guides-old/deep/a.md", b"x")],
    );
    commit_files_at(
        &repo,
        at("2022-01-01T00:00:00Z"),
        "new",
        &[("guides-new/deep/b.md", b"x")],
    );

    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=guides&maximum_depth=1&include_date_from=2021-01-01T00:00:00Z&include_date_to=2023-01-01T00:00:00Z",
            TENANT
        ))
        .await
        .json();

    // Both directories match the name and sit at the depth limit, so the
    // date window is what separates them — the stub rule is the same one the
    // plain date-filtered listing follows.
    assert_eq!(names(&body["files"]), vec!["guides-new"]);
    assert_eq!(
        children(&body["files"], "guides-new")
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

// --- The date filter's safety timer ---------------------------------------

/// A tenant whose history is long enough that dating every one of its files
/// takes real time: one commit per file, so the `updated` walk cannot stop
/// early — the oldest file is only dated by the oldest commit.
async fn seed_long_history(server: &TestServer) -> usize {
    use crate::tests::fixture::{at, commit_files_at};

    const COMMITS: usize = 500;

    server.write_file(TENANT, "seed.md", "seed").await;

    let repo = server.repo_path("docs", "acme");
    let when = at("2020-01-01T00:00:00Z");

    for index in 0..COMMITS {
        let path = format!("file-{:04}.md", index);

        commit_files_at(&repo, when, "add one", &[(path.as_str(), b"x")]);
    }

    COMMITS
}

#[tokio::test]
async fn a_date_filter_that_spends_its_budget_answers_with_what_it_dated() {
    // `limits.date_filter_maximum_ms` is a safety timer, not a deadline the
    // request fails on: the walk stops, the entries dated so far are the
    // answer, and `partial` says so.
    let server = TestServer::builder()
        .date_filter_maximum_ms(1)
        .start()
        .await;

    let commits = seed_long_history(&server).await;

    let body = server
        .get(&format!(
            "{}/files?include_date_from=2019-01-01T00:00:00Z&include_date_to=2021-01-01T00:00:00Z&per_page=500",
            TENANT
        ))
        .await
        .json();

    assert_eq!(body["partial"], true);

    // Every file is inside the window, so a complete answer would hold all of
    // them — the short one holds fewer, and nothing that was not asked for.
    let returned = body["files"].as_array().unwrap().len();

    assert!(
        returned < commits,
        "a budget of 1ms dated all {} files",
        commits
    );

    for name in names(&body["files"]) {
        assert!(name.starts_with("file-"), "unexpected entry {}", name);
    }
}

#[tokio::test]
async fn a_date_filter_answers_in_full_under_the_default_budget() {
    // The same history under the shipped ten-second timer, which no walk of
    // this size comes close to spending: the answer is complete, and says so.
    // The default is only a guard against the pathological case, never
    // something an ordinary listing notices.
    let server = TestServer::start().await;

    let commits = seed_long_history(&server).await;

    let body = server
        .get(&format!(
            "{}/files?include_date_from=2019-01-01T00:00:00Z&include_date_to=2021-01-01T00:00:00Z&per_page=500",
            TENANT
        ))
        .await
        .json();

    assert_eq!(body["partial"], false);
    assert_eq!(body["has_more"], false);

    // Every commit of the fixture, and only those: the tenant's seed file is
    // stamped now and sits outside the window.
    assert_eq!(body["files"].as_array().unwrap().len(), commits);
}

#[tokio::test]
async fn a_listing_without_a_date_filter_is_never_partial() {
    // No date filter walks no history, so the timer has nothing to cut short
    // — the field is there whatever the listing did, so a client can read it
    // without knowing which mode produced the answer.
    let server = TestServer::builder()
        .date_filter_maximum_ms(1)
        .start()
        .await;

    seed_tree(&server).await;

    let body = server.get(&format!("{}/files", TENANT)).await.json();

    assert_eq!(body["partial"], false);
}

// --- Search and depth composition ----------------------------------------

#[tokio::test]
async fn a_matched_directory_at_the_depth_limit_renders_as_a_childless_stub() {
    // `maximum_depth` bounds the descent uniformly: a directory sitting *at*
    // the limit shows because it matched, but nothing below it is walked.
    let server = TestServer::start().await;

    seed_tree(&server).await;

    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=docs&maximum_depth=1",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), vec!["docs"]);
    assert_eq!(
        children(&body["files"], "docs").as_array().unwrap().len(),
        0
    );
}

#[tokio::test]
async fn a_match_below_the_depth_limit_is_never_found() {
    let server = TestServer::start().await;

    seed_tree(&server).await;

    // `advanced.md` lives at depth 3 and is invisible to a depth-2 listing.
    let body = server
        .get(&format!(
            "{}/files?file_name_starts_with=advanced&maximum_depth=2",
            TENANT
        ))
        .await
        .json();

    assert_eq!(names(&body["files"]), Vec::<String>::new());
}

// --- Content that cannot be represented ----------------------------------

#[tokio::test]
async fn a_file_that_is_not_utf8_fails_the_read_rather_than_reading_as_missing() {
    use crate::tests::fixture::commit_files_at;

    let server = TestServer::start().await;

    server.write_file(TENANT, "ok.md", "fine").await;

    // A blob the write route could never have accepted — its `content` is a
    // JSON string — but which a hand-made commit can hold.
    commit_files_at(
        &server.repo_path("docs", "acme"),
        1_780_000_000,
        "binary",
        &[("binary.md", &[0xff, 0xfe, 0x00])],
    );

    let single = server.get(&format!("{}/files/binary.md", TENANT)).await;

    single.expect_status(StatusCode::UNPROCESSABLE_ENTITY);

    assert!(
        single.error_message().contains("binary.md"),
        "{}",
        single.text
    );

    // In a batch it is a hard failure too, naming the path: `null` must
    // strictly mean "not found", never "unreadable".
    let batch = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({ "files": ["ok.md", "binary.md"] }),
        )
        .await;

    batch.expect_status(StatusCode::UNPROCESSABLE_ENTITY);

    assert!(
        batch.error_message().contains("binary.md"),
        "{}",
        batch.text
    );
}

// --- Seeking a packed object ---------------------------------------------

#[tokio::test]
async fn seeking_works_the_same_on_a_packed_object_as_on_a_loose_one() {
    // Loose objects are seeked through a streaming ODB read that stops
    // inflating early; libgit2 cannot stream a packed object, so those fall
    // back to a cursor over the blob. Both must return the same window.
    let server = TestServer::start().await;

    let content = "---\ntitle: T\n---\n# Heading\nbody\n";

    server.write_file(TENANT, "a.md", content).await;

    let query = format!(
        "{}/files/a.md?seek_from_line_starts_with=%5B%22---%22%5D\
         &seek_to_line_starts_with=%24seek_from_line_starts_with",
        TENANT
    );

    let loose = server.get(&query).await.json()["content"].clone();

    assert_eq!(loose, "---\ntitle: T\n---\n");

    // Consolidate every loose object into a packfile, then read again.
    crate::git::GitMaintenance::run(&server.repo_path("docs", "acme"), false, true)
        .expect("maintenance failed");

    assert_eq!(
        crate::git::GitMaintenance::pack_count(&server.repo_path("docs", "acme")),
        1
    );

    let packed = server.get(&query).await.json()["content"].clone();

    assert_eq!(packed, loose);

    // And a whole-file read is unaffected too.
    assert_eq!(
        server.read_file(TENANT, "a.md").await.as_deref(),
        Some(content)
    );
}

/// The read route's `updated_at` / `created_at` for `path`, as returned with
/// both opt-in flags on.
async fn file_dates(server: &TestServer, path: &str) -> (serde_json::Value, serde_json::Value) {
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

/// Parses an RFC 3339 date the API returned, for comparing dates stamped `now`.
fn date(value: &serde_json::Value) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value.as_str().expect("date is not a string"))
        .expect("date is not RFC 3339")
        .into()
}

#[tokio::test]
async fn file_dates_are_absent_unless_asked_for() {
    // API.md: "Each key is present only when its parameter is `true`, so a
    // response without them is unchanged."
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    let plain = server.get(&format!("{}/files/a.md", TENANT)).await.json();

    assert!(plain.get("updated_at").is_none());
    assert!(plain.get("created_at").is_none());

    let off = server
        .get(&format!(
            "{}/files/a.md?include_updated_at=false&include_created_at=false",
            TENANT
        ))
        .await
        .json();

    assert!(off.get("updated_at").is_none());
    assert!(off.get("created_at").is_none());

    let updated = server
        .get(&format!("{}/files/a.md?include_updated_at=true", TENANT))
        .await
        .json();

    assert_eq!(updated["updated_at"], "2022-01-01T00:00:00Z");
    assert!(updated.get("created_at").is_none());

    let created = server
        .get(&format!("{}/files/a.md?include_created_at=true", TENANT))
        .await
        .json();

    assert_eq!(created["created_at"], "2020-01-01T00:00:00Z");
    assert!(created.get("updated_at").is_none());
}

#[tokio::test]
async fn file_dates_are_the_last_change_and_the_creation() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    let (updated, created) = file_dates(&server, "a.md").await;

    assert_eq!(updated, "2022-01-01T00:00:00Z");
    assert_eq!(created, "2020-01-01T00:00:00Z");

    // A file written once was created and last updated by the same commit.
    let (updated, created) = file_dates(&server, "b.md").await;

    assert_eq!(updated, "2021-01-01T00:00:00Z");
    assert_eq!(created, "2021-01-01T00:00:00Z");
}

#[tokio::test]
async fn created_at_follows_moves_back_to_the_original_file() {
    // API.md: "Moves are followed backward, so a file moved (or moved several
    // times, a folder move included) keeps the date it was first created
    // under its original path." The move itself is the latest touch.
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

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
                "destination": "second",
                "allow_prefix_path_recurse": true
            }),
        )
        .await
        .expect_status(StatusCode::OK);

    let (updated, created) = file_dates(&server, "second/a.md").await;

    assert_eq!(created, "2020-01-01T00:00:00Z");
    assert!(date(&updated) > date(&json!("2022-01-01T00:00:00Z")));
}

#[tokio::test]
async fn a_file_created_again_dates_from_its_new_creation() {
    // API.md: "A file deleted and later created again at the same path dates
    // from that later creation."
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    server
        .delete(
            &format!("{}/files/b.md", TENANT),
            json!({ "author": author() }),
        )
        .await
        .expect_status(StatusCode::OK);

    server.write_file(TENANT, "b.md", "again").await;

    let (updated, created) = file_dates(&server, "b.md").await;

    assert!(date(&created) > date(&json!("2021-01-01T00:00:00Z")));
    assert_eq!(created, updated);
}

#[tokio::test]
async fn file_dates_agree_with_the_file_commit_list() {
    // API.md: "`updated_at` is the `committed_at` of that list's first entry
    // and `created_at` the one of the commit that created the file."
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "moved.md" }),
        )
        .await
        .expect_status(StatusCode::OK);

    let commits = server
        .get(&format!("{}/commits?file_path=moved.md", TENANT))
        .await
        .json()["commits"]
        .as_array()
        .expect("commits is not an array")
        .clone();

    let (updated, created) = file_dates(&server, "moved.md").await;

    assert_eq!(updated, commits.first().unwrap()["committed_at"]);
    assert_eq!(created, commits.last().unwrap()["committed_at"]);
}

#[tokio::test]
async fn asking_for_file_dates_does_not_change_a_missing_file_answer() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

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

#[tokio::test]
async fn file_dates_come_last_in_the_read_response() {
    // The raw body, since a parsed `Value` sorts its keys: identity and
    // content first, the opt-in dates at the end of the object.
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    let text = server
        .get(&format!(
            "{}/files/a.md?include_updated_at=true&include_created_at=true",
            TENANT
        ))
        .await
        .text;

    let offsets: Vec<usize> = [
        "\"path\"",
        "\"content\"",
        "\"position\"",
        "\"updated_at\"",
        "\"created_at\"",
    ]
    .iter()
    .map(|key| {
        text.find(key)
            .unwrap_or_else(|| panic!("{} missing: {}", key, text))
    })
    .collect();

    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]), "{}", text);
}

#[tokio::test]
async fn a_batch_read_dates_every_found_file_like_the_single_read() {
    // API.md: the `include` booleans "carry the exact meaning of the single
    // read route's `include_updated_at` / `include_created_at` query
    // parameters", apply to every file found, and a `null` slot stays `null`.
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "moved/a.md" }),
        )
        .await
        .expect_status(StatusCode::OK);

    let body = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            json!({
                "files": ["moved/a.md", "missing.md", "b.md"],
                "include": { "updated_at": true, "created_at": true }
            }),
        )
        .await
        .expect_status(StatusCode::OK)
        .json();

    let files = body["files"].as_array().expect("files is not an array");

    for (slot, path) in [(0, "moved/a.md"), (2, "b.md")] {
        let (updated, created) = file_dates(&server, path).await;

        assert_eq!(files[slot]["updated_at"], updated, "{}", path);
        assert_eq!(files[slot]["created_at"], created, "{}", path);
    }

    assert_eq!(files[0]["created_at"], "2020-01-01T00:00:00Z");
    assert_eq!(files[2]["updated_at"], "2021-01-01T00:00:00Z");
    assert!(files[1].is_null());
}

#[tokio::test]
async fn a_batch_read_carries_only_the_dates_asked_for() {
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    let read = |flags: serde_json::Value| {
        let mut body = json!({ "files": ["a.md"] });

        body.as_object_mut()
            .unwrap()
            .extend(flags.as_object().unwrap().clone());

        body
    };

    let plain = server
        .post(&format!("{}/batch/files/read", TENANT), read(json!({})))
        .await
        .json();

    assert!(plain["files"][0].get("updated_at").is_none());
    assert!(plain["files"][0].get("created_at").is_none());

    let updated = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "include": { "updated_at": true } })),
        )
        .await
        .json();

    assert_eq!(updated["files"][0]["updated_at"], "2022-01-01T00:00:00Z");
    assert!(updated["files"][0].get("created_at").is_none());

    let created = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "include": { "created_at": true } })),
        )
        .await
        .json();

    assert_eq!(created["files"][0]["created_at"], "2020-01-01T00:00:00Z");
    assert!(created["files"][0].get("updated_at").is_none());

    // Raw body: the dates close each slot, as on the single read route.
    let text = server
        .post(
            &format!("{}/batch/files/read", TENANT),
            read(json!({ "include": { "updated_at": true, "created_at": true } })),
        )
        .await
        .text;

    let offsets: Vec<usize> = [
        "\"path\"",
        "\"content\"",
        "\"updated_at\"",
        "\"created_at\"",
    ]
    .iter()
    .map(|key| {
        text.find(key)
            .unwrap_or_else(|| panic!("{} missing: {}", key, text))
    })
    .collect();

    assert!(offsets.windows(2).all(|pair| pair[0] < pair[1]), "{}", text);
}

#[tokio::test]
async fn updated_at_alone_dates_a_moved_file_from_its_move() {
    // `updated_at` asked for alone skips the rename-detecting diff, so the
    // move must still be found as the file's last touch without it.
    let server = TestServer::start().await;

    seed_dated_tree(&server).await;

    server
        .post(
            &format!("{}/files/a.md/move", TENANT),
            json!({ "author": author(), "destination": "moved.md" }),
        )
        .await
        .expect_status(StatusCode::OK);

    let move_date = server
        .get(&format!("{}/commits?per_page=1", TENANT))
        .await
        .json()["commits"][0]["committed_at"]
        .clone();

    let body = server
        .get(&format!(
            "{}/files/moved.md?include_updated_at=true",
            TENANT
        ))
        .await
        .json();

    assert_eq!(body["updated_at"], move_date);
    assert!(body.get("created_at").is_none());
}
