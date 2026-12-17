// githttp-fs
//
// Git-based Content Management System
// Copyright: 2026, Valerian Saliou <valerian@valeriansaliou.name>
// License: Mozilla Public License v2.0 (MPL v2.0)

//! File CRUD routes: listing, read, existence check, write, delete, move, and
//! reorder (a file's position in its parent directory's order index — the one
//! route here that writes an order index rather than a file).
//!
//! See `routes/mod.rs` for the shared handler shape (validate → lock →
//! blocking git op → hook enqueue → maintenance arm) that every write
//! handler here follows.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use std::collections::HashSet;
use std::time::Duration;

use crate::{
    error::AppError,
    git,
    hooks::HookJob,
    order, reserved,
    routes::AuthorRequest,
    seek::{SeekBody, SeekFilter, SeekOptions},
    state::AppState,
    util::{run_blocking, run_tenant_read},
    validate,
};

/// Query parameters for the listing endpoint. All optional: the bare
/// endpoint returns page 1 of the full recursive tree.
#[derive(Deserialize)]
pub struct ListFilesQuery {
    /// Folder to root the listing at (e.g. `/docs`); repo root if omitted.
    pub prefix_path: Option<String>,
    /// How many directory levels to descend from the listing root; full
    /// recursion if omitted.
    pub maximum_depth: Option<u32>,
    /// When true, hidden entries (names starting with `.`, per the Unix
    /// convention) are included in the listing; excluded if omitted or false.
    pub include_hidden_files: Option<bool>,
    /// When set, narrows the listing to files *and directories* whose leaf
    /// name begins with the given prefix(es), compared case-insensitively (a
    /// matched directory brings its subtree along). Accepts either a bare
    /// string (a single prefix) or a JSON-array string of prefixes, e.g.
    /// `["intro", "readme"]` — an entry matches if its leaf name begins with
    /// *any* of them. Empty is rejected (`400`).
    pub file_name_starts_with: Option<String>,
    /// When set, narrows the listing to exactly the paths named, each relative
    /// to `prefix_path` when one is set. Same two spellings as
    /// `file_name_starts_with` (a bare string or a JSON-array string, e.g.
    /// `["intro.md", "docs/guides/setup.md"]`), and the same `400` on an empty
    /// value. A path HEAD does not hold is left out of the result rather than
    /// erroring — the parameter says what the caller wants, not what it
    /// believes exists. Mutually exclusive with `file_name_starts_with`: they
    /// are two ways of selecting, and combining them would only ever
    /// intersect one with the other.
    pub file_paths: Option<String>,
    /// Lower bound (inclusive) of the created/updated date-range filter, as an
    /// RFC 3339 date-time (e.g. `2026-06-16T10:00:00Z`).
    pub include_date_from: Option<String>,
    /// Upper bound (exclusive) of the created/updated date-range filter, as an
    /// RFC 3339 date-time.
    pub include_date_to: Option<String>,
    /// Which date the range applies to: `updated` (default) or `created`.
    /// Its value is always validated, but the filter is only active — and the
    /// history walk only paid for — when at least one bound is set.
    pub include_date_type: Option<String>,
    /// When true, every level of the listing is ordered by the stored order
    /// index of the directory it belongs to; unlisted entries follow in the
    /// ordinary order. Defaults to false, so no existing caller's results
    /// change — and so the per-directory index reads it costs are only paid
    /// for by callers that want them.
    pub apply_order_index: Option<bool>,
    /// The index an entry the order index does not name is treated as holding,
    /// so unordered entries can be placed *among* the ordered ones instead of
    /// behind them: `0` (or any negative value) lifts them above every ordered
    /// entry, `2` slots them between the index's second and third entries. Left
    /// unset, unlisted entries follow the ordered ones, as they always have.
    /// Only meaningful together with `apply_order_index=true`; passing it alone
    /// changes nothing.
    pub implicit_order_default_index: Option<i64>,
    pub page: Option<usize>,
    pub per_page: Option<usize>,
}

// Pagination bounds shared with the commits endpoint: a generous default,
// and a hard cap so a caller cannot request unbounded response sizes.
const DEFAULT_PER_PAGE: usize = 100;
const MAX_PER_PAGE: usize = 500;

/// Query parameters for the count endpoint. All optional: the bare endpoint
/// counts the full recursive tree. The first three carry the exact
/// semantics of their `ListFilesQuery` namesakes.
#[derive(Deserialize)]
pub struct CountFilesQuery {
    /// Folder to root the count at (e.g. `/docs`); repo root if omitted.
    pub prefix_path: Option<String>,
    /// How many directory levels to descend from the count root; full
    /// recursion if omitted.
    pub maximum_depth: Option<u32>,
    /// When true, hidden entries (names starting with `.`, per the Unix
    /// convention) are included in the count; excluded if omitted or false.
    pub include_hidden_files: Option<bool>,
    /// A JSON array of file extensions as a string (query parameters are
    /// strings), e.g. `["md", "mdx"]`; when set, only files carrying one of
    /// these extensions are counted. Omitted: every file counts.
    pub restrict_file_extensions: Option<String>,
}

/// Body of the batch read endpoint: the entries to read, plus an optional
/// seek window applied to every file that does not carry its own (see
/// `seek.rs` for the field formats), and the opt-in history dates applied
/// to every file found, nested under `include` the way the seek window is
/// nested under `seek`.
#[derive(Deserialize)]
pub struct BatchReadFilesRequest {
    pub files: Vec<BatchReadFileRequest>,
    pub seek: Option<SeekBody>,
    pub include: Option<BatchReadIncludeBody>,
}

/// The batch read `include` object: the single read route's
/// `include_updated_at` / `include_created_at` query parameters as JSON
/// booleans, without the `include_` prefix since they already nest under
/// `"include"` (the same convention `SeekBody` follows for `seek_*`).
#[derive(Default, Deserialize)]
pub struct BatchReadIncludeBody {
    pub updated_at: Option<bool>,
    pub created_at: Option<bool>,
}

/// One entry of the batch read `files` array: either a bare path string,
/// or an object holding the path plus an optional per-file seek window.
/// When the per-file `seek` is set it *replaces* the request-level `seek`
/// for that file (no field-by-field merge).
#[derive(Deserialize)]
#[serde(untagged)]
pub enum BatchReadFileRequest {
    Path(String),
    Options {
        path: String,
        seek: Option<SeekBody>,
    },
}

impl BatchReadFileRequest {
    /// The raw path and optional per-file seek, whichever spelling was used.
    fn parts(&self) -> (&str, Option<&SeekBody>) {
        match self {
            Self::Path(path) => (path, None),
            Self::Options { path, seek } => (path, seek.as_ref()),
        }
    }
}

/// Query parameters for the single-file read route: the three `seek_*`
/// line-window filters (the same fields as [`SeekOptions`], which they are
/// handed to) and the two opt-in history dates. The dates default to off
/// so a read that does not ask opens no dates index.
#[derive(Deserialize)]
pub struct ReadFileQuery {
    pub seek_from_line_starts_with: Option<String>,
    pub seek_to_line_starts_with: Option<String>,
    pub seek_lines_maximum: Option<usize>,
    pub include_updated_at: Option<bool>,
    pub include_created_at: Option<bool>,
}

/// The read route's response. A struct rather than `json!` so the keys keep
/// this order on the wire (a `json!` object sorts them): the file's identity
/// and content first, the opt-in dates last. Each date is left out entirely
/// when it was not asked for (the outer `None`), so a response without the
/// flags is unchanged, and is `null` when asked for but not recorded.
#[derive(Serialize)]
struct ReadFileResponse {
    path: String,
    content: String,
    position: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<Option<DateTime<Utc>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<Option<DateTime<Utc>>>,
}

/// One found slot of the batch read response: the same shape as the single
/// read route minus `position` (see `batch_read_files`), with the opt-in
/// dates last: left out when not asked for, `null` when not recorded.
#[derive(Serialize)]
struct BatchReadFileResponse {
    path: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<Option<DateTime<Utc>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<Option<DateTime<Utc>>>,
}

/// The batch read response. A struct rather than `json!` for the same reason
/// as [`ReadFileResponse`]: wrapping the slots in a `json!` object would
/// turn each one back into a key-sorted map.
#[derive(Serialize)]
struct BatchReadFilesResponse {
    files: Vec<Option<BatchReadFileResponse>>,
}

/// Query parameters for the existence endpoint.
#[derive(Deserialize)]
pub struct FileExistsQuery {
    /// When true, a path resolving to a folder counts as existing too, so the
    /// endpoint answers "is there anything at this path" rather than "is there
    /// a file at this path". Defaults to false — folders stay invisible.
    pub check_prefix_path: Option<bool>,
}

#[derive(Deserialize)]
pub struct WriteFileRequest {
    pub author: AuthorRequest,
    pub content: String,
    pub message: Option<String>,
}

#[derive(Deserialize)]
pub struct DeleteFileRequest {
    pub author: AuthorRequest,
    pub message: Option<String>,
    /// When true and the path resolves to a folder, the deletion recurses over
    /// every file beneath it, in one commit. Defaults to false, in which case
    /// a folder path is simply "not a file" and answers `404` — so this heavy,
    /// destructive mode can never be entered by accident.
    ///
    /// Lives in the body rather than the query string because it changes *what
    /// the write does*, alongside `author` and `message`, instead of shaping a
    /// read.
    pub allow_prefix_path_recurse: Option<bool>,
}

#[derive(Deserialize)]
pub struct MoveFileRequest {
    pub author: AuthorRequest,
    pub destination: String,
    pub message: Option<String>,
    /// When true and the source path resolves to a folder, the whole subtree
    /// is relocated under `destination`, in one commit. Same default and same
    /// rationale for living in the body as its `DeleteFileRequest` namesake.
    pub allow_prefix_path_recurse: Option<bool>,
}

#[derive(Deserialize)]
pub struct ReorderFileRequest {
    pub author: AuthorRequest,
    /// Where the entry should sit in its parent directory's order index,
    /// zero-based, counted against the index's other entries. Must be a number;
    /// a position past the end of the index is clamped to the tail.
    ///
    /// `-1` is the one accepted negative value and means the opposite: drop the
    /// entry from the index, leaving it implicitly ordered again. It is the
    /// value the read route reports for an unlisted file, so what a caller reads
    /// back is what it can send.
    pub position: i64,
    /// Where the siblings the index does not name yet are folded in when it is
    /// materialised, carrying the listing parameter's meaning exactly: unset
    /// leaves them behind everything the index lists, `0` (or any negative
    /// value) lifts them above it, `2` slots them between the index's second and
    /// third entries.
    ///
    /// A caller reordering inside a rendered listing passes the same value it
    /// rendered with, and the index it gets back pins what it was looking at.
    /// Inert with `position: -1`, which materialises nothing.
    pub implicit_order_default_index: Option<i64>,
    /// Whether the index materialised around the positioned entry may hold
    /// dot-prefixed (hidden) siblings. Defaults to false, which keeps them out
    /// of the generated index — the same judgement `include_hidden_files=false`
    /// makes on a listing, and the right default for an index the server
    /// generates rather than one the caller dictates entry by entry.
    ///
    /// It becomes **required** (as `true`) when the positioned entry is itself
    /// hidden: pinning a dot-file has to be asked for, and asking for it
    /// through the same flag that decides its siblings' fate keeps one answer
    /// per request. `_implicit_` names what it governs — the entries folded in
    /// implicitly — which is also why it is inert with `position: -1`, where
    /// nothing is materialised.
    pub implicit_allow_hidden_files: Option<bool>,
    pub message: Option<String>,
    /// When true, the path may name a folder instead of a file, giving the
    /// folder itself a position among its siblings. Defaults to false — only
    /// files are positionable, and a folder path is then simply "not a file" and
    /// answers `404`.
    ///
    /// Lives in the body for the same reason as its `DeleteFileRequest` and
    /// `MoveFileRequest` namesakes: it changes *what the write does*, alongside
    /// `author`, `position` and `message`, rather than shaping a read. It is
    /// named without their `_recurse` suffix because nothing here recurses — a
    /// folder's position is one entry in one index, exactly as a file's is, and
    /// the folder's own contents are untouched.
    pub allow_prefix_path: Option<bool>,
}

/// Decodes the `file_name_starts_with` query value into its list of prefixes.
/// A value that looks like a JSON array (its first non-whitespace character is
/// `[`) must be a valid JSON array of strings; any other value is taken
/// verbatim as a single prefix — the original bare-string spelling, kept for
/// backward compatibility. Empty arrays and empty prefixes are rejected with
/// `400`: an empty prefix would match every entry (indistinguishable from
/// omitting the parameter), an empty array none — both only caller bugs.
fn parse_file_name_prefixes(raw: &str) -> Result<Vec<String>, AppError> {
    let prefixes = if raw.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<String>>(raw).map_err(|_err| AppError::InvalidOperation {
            reason:
                "file_name_starts_with must be a string or a JSON array of strings, e.g. [\"intro\", \"readme\"]"
                    .to_string(),
        })?
    } else {
        vec![raw.to_string()]
    };

    if prefixes.is_empty() {
        return Err(AppError::InvalidOperation {
            reason: "file_name_starts_with must contain at least one prefix".to_string(),
        });
    }

    if prefixes.iter().any(|prefix| prefix.is_empty()) {
        return Err(AppError::InvalidOperation {
            reason: "file_name_starts_with must not be empty".to_string(),
        });
    }

    Ok(prefixes)
}

/// Decodes the `file_paths` query value into its list of paths, accepting the
/// same two spellings as `file_name_starts_with` (a JSON array of strings, or a
/// bare value taken as a single path) and sanitising each one with the rules of
/// the read route's `*path` — with folder paths tolerated, since naming a folder
/// is a legitimate way to ask for its subtree. An empty value or an empty array
/// is rejected (`400`): both can only be caller bugs, the first selecting
/// nothing and the second indistinguishable from omitting the parameter.
///
/// Duplicates are *not* rejected, unlike on the batch read route: a listing is
/// a tree built by name rather than an index-aligned array, so naming the same
/// path twice builds the same node once and asks a question with one answer.
fn parse_file_paths(raw: &str) -> Result<Vec<String>, AppError> {
    let paths = if raw.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<String>>(raw).map_err(|_err| AppError::InvalidOperation {
            reason:
                "file_paths must be a string or a JSON array of strings, e.g. [\"intro.md\", \"docs/setup.md\"]"
                    .to_string(),
        })?
    } else {
        vec![raw.to_string()]
    };

    if paths.is_empty() {
        return Err(AppError::InvalidOperation {
            reason: "file_paths must contain at least one path".to_string(),
        });
    }

    paths
        .iter()
        .map(|path| validate::file_or_folder_path(path).map(str::to_string))
        .collect()
}

/// Parses a single RFC 3339 date-time query value into UTC, mapping any
/// malformed value to a `400` naming the parameter (strict validation — only
/// the RFC 3339 spelling is accepted).
fn parse_rfc3339(raw: &str, parameter: &str) -> Result<DateTime<Utc>, AppError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|date_time| date_time.with_timezone(&Utc))
        .map_err(|_err| AppError::InvalidOperation {
            reason: format!(
                "{} must be an RFC 3339 date-time, e.g. 2026-06-16T10:00:00Z",
                parameter
            ),
        })
}

/// Builds the optional created/updated date-range filter from the three query
/// parameters. `include_date_type` is validated strictly whenever present
/// (only `updated` or `created`, defaulting to `updated`), but the filter is
/// left inactive — so the listing keeps its cheap tree-only fast path and no
/// commit history is walked — unless at least one date bound is given. When
/// both bounds are present, `from` must be strictly before `to` (the window
/// is `[from, to)`, so equal bounds would select nothing).
fn parse_date_filter(
    from: Option<&str>,
    to: Option<&str>,
    date_type: Option<&str>,
    budget: Option<Duration>,
) -> Result<Option<git::DateFilter>, AppError> {
    let kind = match date_type {
        None | Some("updated") => git::DateKind::Updated,
        Some("created") => git::DateKind::Created,
        Some(other) => {
            return Err(AppError::InvalidOperation {
                reason: format!(
                    "include_date_type must be 'updated' or 'created': {}",
                    other
                ),
            })
        }
    };

    let from = from
        .map(|raw| parse_rfc3339(raw, "include_date_from"))
        .transpose()?;
    let to = to
        .map(|raw| parse_rfc3339(raw, "include_date_to"))
        .transpose()?;

    // No bound set: the type is validated but the filter stays inactive, so
    // the listing avoids the history walk entirely.
    if from.is_none() && to.is_none() {
        return Ok(None);
    }

    if let (Some(from), Some(to)) = (from, to) {
        if from >= to {
            return Err(AppError::InvalidOperation {
                reason: "include_date_from must be strictly before include_date_to".to_string(),
            });
        }
    }

    Ok(Some(git::DateFilter {
        from,
        to,
        kind,
        budget,
    }))
}

/// GET /:collection_id/:tenant_id/files
/// Returns the repository contents as a recursive file tree.
/// Accepts an optional `prefix_path` query parameter (e.g. `?prefix_path=/docs`) to scope
/// the listing to a specific sub-directory. The path must be a folder and must
/// not escape the repository root (`..' components are rejected).
///
/// Pagination is *parent-based*: `page`/`per_page` window over the
/// root-level entries of the listing, each carrying its full subtree.
/// Combined with `maximum_depth` this lets clients bound response size on
/// arbitrarily large repositories.
pub async fn list_files(
    State(state): State<AppState>,
    Path((collection_id, tenant_id)): Path<(String, String)>,
    Query(query): Query<ListFilesQuery>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    // An empty sanitised prefix ("/" or "") means "repo root", which is the
    // same as no prefix at all — normalise it to None here so the git layer
    // only ever sees a meaningful prefix.
    let path_prefix: Option<String> = query
        .prefix_path
        .as_deref()
        .map(validate::folder_path)
        .transpose()?
        .filter(|p| !p.is_empty())
        .map(|p| p.to_string());

    // maximum_depth=0 would mean "list nothing", which is more likely a
    // caller bug than an intent — reject it explicitly.
    let maximum_depth: Option<usize> = match query.maximum_depth {
        Some(0) => {
            return Err(AppError::InvalidOperation {
                reason: "maximum_depth must be at least 1".to_string(),
            })
        }
        Some(d) => Some(d as usize),
        None => None,
    };

    let include_hidden_files = query.include_hidden_files.unwrap_or(false);

    // Accepts either a bare string (a single prefix) or a JSON-array string
    // of prefixes (query parameters are strings, so an array travels the same
    // way `seek_from_line_starts_with` does), so several prefixes can be
    // searched at once — an entry matches if its leaf name begins with *any*
    // of them.
    let file_name_starts_with: Option<Vec<String>> = query
        .file_name_starts_with
        .as_deref()
        .map(parse_file_name_prefixes)
        .transpose()?;

    // Two selections over the same tree, so one request carries at most one:
    // together they could only intersect, which no caller asking for exact
    // paths wants and which would hide a typo behind an empty result.
    if query.file_name_starts_with.is_some() && query.file_paths.is_some() {
        return Err(AppError::InvalidOperation {
            reason: "file_name_starts_with and file_paths must not be combined".to_string(),
        });
    }

    // Paths are relative to `prefix_path` when one is set — the caller spells
    // them against the listing root it asked for, exactly as the response
    // reports them against it.
    let file_paths: Option<Vec<String>> = query
        .file_paths
        .as_deref()
        .map(parse_file_paths)
        .transpose()?;

    let date_filter = parse_date_filter(
        query.include_date_from.as_deref(),
        query.include_date_to.as_deref(),
        query.include_date_type.as_deref(),
        // Zero is the operator turning the timer off, which is the one way
        // back to a walk that always runs to completion.
        match state.config.limits.date_filter_maximum_ms {
            0 => None,
            maximum => Some(Duration::from_millis(maximum)),
        },
    )?;

    // The options object *is* the opt-in: absent, the git layer does not read a
    // single index. `implicit_order_default_index` is inert on its own, exactly
    // as `include_date_type` is without a date bound.
    let order_options: Option<git::OrderOptions> = query
        .apply_order_index
        .unwrap_or(false)
        .then_some(git::OrderOptions {
            implicit_default_index: query.implicit_order_default_index,
        });

    let page = query.page.unwrap_or(1).max(1);
    let per_page = query
        .per_page
        .unwrap_or(DEFAULT_PER_PAGE)
        .clamp(1, MAX_PER_PAGE);

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path_prefix = ?path_prefix, maximum_depth = ?maximum_depth, include_hidden_files = include_hidden_files, file_name_starts_with = ?file_name_starts_with, file_paths = ?file_paths, date_filter = ?date_filter, order_options = ?order_options, page = page, per_page = per_page, "handling list files request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let tenant_id_for_task = tenant_id.clone();

    let listing = run_tenant_read(
        &repo_path.clone(),
        &tenant_id,
        state.config.limits.read_budget(),
        // A date filter walks history (see `AppState::get_history_gate`).
        date_filter
            .is_some()
            .then(|| state.get_history_gate(&format!("{}/{}", collection_id, tenant_id))),
        move || {
            git::GitFiles::list_files(
                &repo_path,
                &tenant_id_for_task,
                path_prefix.as_deref(),
                maximum_depth,
                include_hidden_files,
                file_name_starts_with.as_deref(),
                file_paths.as_deref(),
                date_filter,
                order_options,
                page,
                per_page,
            )
        },
    )
    .await?;

    tracing::debug!(tenant_id = %tenant_id, page = page, returned = listing.nodes.len(), has_more = listing.has_more, partial = listing.partial, "list files tree response ready");

    Ok(Json(json!({
        "page": page,
        "per_page": per_page,
        "has_more": listing.has_more,
        "partial": listing.partial,
        "files": listing.nodes,
    })))
}

/// GET /:collection_id/:tenant_id/count/files
/// Returns file and directory count statistics for the repository.
///
/// `prefix_path`, `maximum_depth` and `include_hidden_files` scope the
/// count exactly like the listing endpoint (sub-directory root, depth
/// bound, hidden filter). `restrict_file_extensions` — a JSON-array string,
/// same wire spelling as the `seek_*` prefix lists — narrows the file count
/// to files carrying one of the given extensions, compared
/// case-insensitively; directories are counted regardless.
pub async fn count_files(
    State(state): State<AppState>,
    Path((collection_id, tenant_id)): Path<(String, String)>,
    Query(query): Query<CountFilesQuery>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    // An empty sanitised prefix ("/" or "") means "repo root", which is the
    // same as no prefix at all — normalise it to None here so the git layer
    // only ever sees a meaningful prefix.
    let path_prefix: Option<String> = query
        .prefix_path
        .as_deref()
        .map(validate::folder_path)
        .transpose()?
        .filter(|p| !p.is_empty())
        .map(|p| p.to_string());

    // maximum_depth=0 would mean "count nothing", which is more likely a
    // caller bug than an intent — reject it explicitly.
    let maximum_depth: Option<usize> = match query.maximum_depth {
        Some(0) => {
            return Err(AppError::InvalidOperation {
                reason: "maximum_depth must be at least 1".to_string(),
            })
        }
        Some(d) => Some(d as usize),
        None => None,
    };

    let include_hidden_files = query.include_hidden_files.unwrap_or(false);

    let restrict_file_extensions: Option<Vec<String>> = query
        .restrict_file_extensions
        .as_deref()
        .map(parse_restrict_file_extensions)
        .transpose()?;

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path_prefix = ?path_prefix, maximum_depth = ?maximum_depth, include_hidden_files = include_hidden_files, restrict_file_extensions = ?restrict_file_extensions, "handling count files request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let tenant_id_for_task = tenant_id.clone();

    let counts = run_tenant_read(
        &repo_path.clone(),
        &tenant_id,
        state.config.limits.read_budget(),
        None,
        move || {
            git::GitFiles::count_files(
                &repo_path,
                &tenant_id_for_task,
                path_prefix.as_deref(),
                maximum_depth,
                include_hidden_files,
                restrict_file_extensions.as_deref(),
            )
        },
    )
    .await?;

    tracing::debug!(tenant_id = %tenant_id, files = counts.files, directories = counts.directories, "count files response ready");

    Ok(Json(json!({
        "files": counts.files,
        "directories": counts.directories,
    })))
}

/// Decodes and validates the `restrict_file_extensions` query parameter
/// from its JSON-array-string spelling. Entries are normalised by trimming
/// leading dots (`".md"` and `"md"` name the same extension); a non-array
/// value, an empty array, or an entry left empty after trimming are all
/// caller bugs and rejected with a `400`.
fn parse_restrict_file_extensions(raw: &str) -> Result<Vec<String>, AppError> {
    let extensions: Vec<String> =
        serde_json::from_str(raw).map_err(|_err| AppError::InvalidOperation {
            reason:
                "restrict_file_extensions must be a JSON array of strings, e.g. [\"md\", \"mdx\"]"
                    .to_string(),
        })?;

    if extensions.is_empty() {
        return Err(AppError::InvalidOperation {
            reason: "restrict_file_extensions must contain at least one extension".to_string(),
        });
    }

    let normalized: Vec<String> = extensions
        .iter()
        .map(|extension| extension.trim_start_matches('.').to_string())
        .collect();

    if normalized.iter().any(|extension| extension.is_empty()) {
        return Err(AppError::InvalidOperation {
            reason: "restrict_file_extensions extensions must not be empty".to_string(),
        });
    }

    Ok(normalized)
}

/// GET /:collection_id/:tenant_id/files/*path
/// Returns the file content, path, and its position in its parent directory's
/// file order index as JSON (`-1` when the index does not name it, or the
/// directory has no index).
///
/// Optional `seek_*` query parameters (`seek_from_line_starts_with`,
/// `seek_to_line_starts_with`, `seek_lines_maximum`) narrow `content` to a
/// line window — see `seek.rs` for the exact semantics and accepted
/// formats. The seek runs inside the git read so it can scan the blob as a
/// line stream instead of decoding it whole.
///
/// Optional `include_updated_at` / `include_created_at` (default `false`)
/// add the file's `updated_at` and `created_at`, read from its directory's
/// dates index. Each key is present only when asked for, and `null` when
/// the index records no such date for the file.
pub async fn read_file(
    State(state): State<AppState>,
    Path((collection_id, tenant_id, file_path)): Path<(String, String, String)>,
    Query(query): Query<ReadFileQuery>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();
    let file_path = validate::file_path(&file_path)?.to_string();

    let seek = SeekOptions {
        seek_from_line_starts_with: query.seek_from_line_starts_with,
        seek_to_line_starts_with: query.seek_to_line_starts_with,
        seek_lines_maximum: query.seek_lines_maximum,
    }
    .parse()?;

    let dates = git::FileDateOptions {
        updated: query.include_updated_at.unwrap_or(false),
        created: query.include_created_at.unwrap_or(false),
    };

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path = %file_path, seek = ?seek, dates = ?dates, "handling read file request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let file_path_for_task = file_path.clone();
    let tenant_id_for_task = tenant_id.clone();

    let file = run_tenant_read(
        &repo_path.clone(),
        &tenant_id,
        state.config.limits.read_budget(),
        None,
        move || {
            git::GitFiles::read_file(
                &repo_path,
                &tenant_id_for_task,
                &file_path_for_task,
                &seek,
                dates,
            )
        },
    )
    .await?;

    Ok(Json(ReadFileResponse {
        path: file_path,
        content: file.content,
        position: file.position,
        updated_at: dates.updated.then_some(file.updated_at),
        created_at: dates.created.then_some(file.created_at),
    }))
}

/// POST /:collection_id/:tenant_id/batch/files/read
/// Reads several files in one request. The response array is index-aligned
/// with the request's `files` array: each slot is either the same
/// `{ path, content }` object the single read route returns, or `null`
/// when that path does not exist (or is a folder). Each entry is a bare
/// path string or a `{ path, seek? }` object; an optional request-level
/// `seek` object applies the same line window to every file, and an
/// entry-level `seek` replaces it for that file. An optional `include`
/// object (`updated_at` / `created_at`, each default `false`) adds each
/// found file's recorded dates at the end of its slot (`null` when not
/// recorded), each directory's dates index read once per batch.
///
/// The whole request is rejected upfront (400) when a path is invalid,
/// paths are duplicated, or more than `limits.batch_read_maximum_files`
/// paths are asked for — a safety cap against unbounded response sizes.
/// A file that exists but cannot be represented (invalid UTF-8) fails the
/// whole batch with a 422, so `null` strictly means "not found".
pub async fn batch_read_files(
    State(state): State<AppState>,
    Path((collection_id, tenant_id)): Path<(String, String)>,
    Json(body): Json<BatchReadFilesRequest>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    if body.files.is_empty() {
        return Err(AppError::InvalidOperation {
            reason: "files must contain at least one path".to_string(),
        });
    }

    let maximum_files = state.config.limits.batch_read_maximum_files;

    if body.files.len() > maximum_files {
        return Err(AppError::InvalidOperation {
            reason: format!(
                "files must not contain more than {} paths ({} requested)",
                maximum_files,
                body.files.len()
            ),
        });
    }

    let global_seek = body.seek.unwrap_or_default().parse()?;

    // Sanitise every path with the same rules as the single read route,
    // *before* the uniqueness check so that two spellings of the same file
    // (e.g. `a.md` and `/a.md`) are caught as duplicates. Each entry's
    // effective seek is resolved here too: its own window when it carries
    // one, the request-level window otherwise.
    let mut seen_paths = HashSet::new();
    let mut file_reads: Vec<(String, SeekFilter)> = Vec::with_capacity(body.files.len());

    for (index, entry) in body.files.iter().enumerate() {
        let (raw_path, entry_seek) = entry.parts();

        let file_path = validate::file_path(raw_path)?.to_string();

        if !seen_paths.insert(file_path.clone()) {
            return Err(AppError::InvalidOperation {
                reason: format!("files must be unique: '{}' is requested twice", file_path),
            });
        }

        let seek = match entry_seek {
            None => global_seek.clone(),

            // Prefix validation errors with the entry's index so the caller
            // knows which per-file seek is malformed (the request-level one
            // reports without a prefix).
            Some(entry_seek) => entry_seek.parse().map_err(|err| match err {
                AppError::InvalidOperation { reason } => AppError::InvalidOperation {
                    reason: format!("files[{}]: {}", index, reason),
                },
                other => other,
            })?,
        };

        file_reads.push((file_path, seek));
    }

    let include = body.include.unwrap_or_default();
    let dates = git::FileDateOptions {
        updated: include.updated_at.unwrap_or(false),
        created: include.created_at.unwrap_or(false),
    };

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, count = file_reads.len(), seek = ?global_seek, dates = ?dates, "handling batch read files request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let file_reads_for_task = file_reads.clone();

    let tenant_id_for_task = tenant_id.clone();

    let contents = run_tenant_read(
        &repo_path.clone(),
        &tenant_id,
        state.config.limits.read_budget(),
        None,
        move || {
            git::GitFiles::batch_read_files(
                &repo_path,
                &tenant_id_for_task,
                &file_reads_for_task,
                dates,
            )
        },
    )
    .await?;

    let files: Vec<Option<BatchReadFileResponse>> = file_reads
        .into_iter()
        .zip(contents)
        .map(|((path, _seek), read)| {
            read.map(|(content, found)| BatchReadFileResponse {
                path,
                content,
                updated_at: dates.updated.then_some(found.updated_at),
                created_at: dates.created.then_some(found.created_at),
            })
        })
        .collect();

    Ok(Json(BatchReadFilesResponse { files }))
}

/// HEAD /:collection_id/:tenant_id/files/*path
/// Returns 200 with no body when the file exists in HEAD, 404 otherwise.
/// Cheaper than GET as the blob content is never loaded.
///
/// With `?check_prefix_path=true` a folder at that path counts as existing
/// too — the answer becomes "is there anything here", which is what a caller
/// about to recurse a delete or a move needs to know. Both kinds are read
/// from HEAD's tree entry, so the check stays a single tree lookup either way.
pub async fn file_exists(
    State(state): State<AppState>,
    Path((collection_id, tenant_id, file_path)): Path<(String, String, String)>,
    Query(query): Query<FileExistsQuery>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    let check_prefix_path = query.check_prefix_path.unwrap_or(false);

    // Folders are naturally spelled with a trailing slash, so tolerate one
    // once folders are in scope at all.
    let file_path = if check_prefix_path {
        validate::file_or_folder_path(&file_path)?
    } else {
        validate::file_path(&file_path)?
    }
    .to_string();

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path = %file_path, check_prefix_path = check_prefix_path, "handling file existence request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let file_path_for_task = file_path.clone();

    let tenant_id_for_task = tenant_id.clone();

    let kind = run_tenant_read(
        &repo_path.clone(),
        &tenant_id,
        state.config.limits.read_budget(),
        None,
        move || git::GitFiles::path_kind(&repo_path, &tenant_id_for_task, &file_path_for_task),
    )
    .await?;

    match kind {
        git::PathKind::File => Ok(StatusCode::OK),
        git::PathKind::Directory if check_prefix_path => Ok(StatusCode::OK),
        _ => Err(AppError::FileNotFound { path: file_path }),
    }
}

/// PUT /:collection_id/:tenant_id/files/*path
/// Creates or updates a file, commits the change, and fires a hook.
///
/// PUT is idempotent by design: the caller does not need to know whether the
/// file exists. The server decides created-vs-updated from HEAD's tree and
/// reflects that in both the auto-generated commit message and the hook
/// event kind. Idempotency extends to content: re-PUTting a file with the
/// exact content HEAD already holds creates no commit and fires no hook —
/// the response carries HEAD's sha instead. This is also the endpoint that
/// lazily initialises a tenant repository on first use — there is no
/// explicit "create tenant" call.
pub async fn write_file(
    State(state): State<AppState>,
    Path((collection_id, tenant_id, file_path)): Path<(String, String, String)>,
    Json(body): Json<WriteFileRequest>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();
    let file_path = validate::file_path(&file_path)?.to_string();

    validate::file_extension(
        &file_path,
        state.config.limits.allowed_extensions.as_deref(),
    )?;

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path = %file_path, "handling write file request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let lock_key = format!("{}/{}", collection_id, tenant_id);
    let lock = state.get_repo_lock(&lock_key);
    let _lock_guard = lock.lock().await;

    let WriteFileRequest {
        author,
        content,
        message,
    } = body;

    let repo_path_for_maintenance = repo_path.clone();
    let checkout_files = state.config.server.checkout_files;

    let (commit_sha, file_change) = run_blocking(move || {
        git::GitFiles::write_file(
            &repo_path,
            &file_path,
            &content,
            message.as_deref(),
            &author.name,
            &author.email,
            checkout_files,
        )
    })
    .await?;

    // A `None` change means the content already matched HEAD: no commit was
    // created, so there is nothing for downstream systems to sync and no new
    // objects for maintenance to consolidate. The returned sha is HEAD's —
    // the commit whose tree already contains exactly this content.
    let Some(file_change) = file_change else {
        tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "content unchanged, no commit created");

        return Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))));
    };

    tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "file write committed, enqueuing hook delivery");

    // Enqueued while the tenant write lock is still held, so per-tenant hook
    // order always matches commit order.
    // Announced to replicas under the same lock. Unlike the hook job
    // this is a latency hint rather than a source of truth: a replica
    // reacts by pulling, so a dropped announcement costs nothing but
    // the wait for its next reconcile.
    state
        .replication
        .repository_updated(&collection_id, &tenant_id, &commit_sha);

    state.hook_queue.enqueue(
        &lock_key,
        HookJob::new(
            collection_id,
            tenant_id,
            commit_sha.clone(),
            Utc::now(),
            vec![file_change],
        ),
    );

    state
        .maintenance
        .schedule(&lock_key, repo_path_for_maintenance, lock.clone());

    Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))))
}

/// DELETE /:collection_id/:tenant_id/files/*path
/// Deletes a file, commits the removal, and fires a hook.
///
/// With `allow_prefix_path_recurse: true` in the body the path may also name a
/// folder, in which case every file beneath it is removed in one commit and
/// one `file.deleted` hook fires per file. Without the opt-in a folder path is
/// simply not a file and answers `404`, so this destructive mode is never
/// entered by accident.
pub async fn delete_file(
    State(state): State<AppState>,
    Path((collection_id, tenant_id, file_path)): Path<(String, String, String)>,
    Json(body): Json<DeleteFileRequest>,
) -> Result<impl IntoResponse, AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    let allow_prefix_path_recurse = body.allow_prefix_path_recurse.unwrap_or(false);

    // Folders are naturally spelled with a trailing slash, so tolerate one
    // once folders are in scope at all.
    let file_path = if allow_prefix_path_recurse {
        validate::file_or_folder_path(&file_path)?
    } else {
        validate::file_path(&file_path)?
    }
    .to_string();

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path = %file_path, allow_prefix_path_recurse = allow_prefix_path_recurse, "handling delete file request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let lock_key = format!("{}/{}", collection_id, tenant_id);
    let lock = state.get_repo_lock(&lock_key);
    let _lock_guard = lock.lock().await;

    let DeleteFileRequest {
        author,
        message,
        allow_prefix_path_recurse: _,
    } = body;

    let repo_path_for_maintenance = repo_path.clone();

    // Which of the two operations to run is decided from HEAD's tree, under
    // the write lock, so the classification cannot go stale before the commit
    // it drives. The lookup is only paid for when the caller opted in — with
    // recursion off the single-file path is unchanged, folder and all.
    let recurse_directory = if allow_prefix_path_recurse {
        let repo_path_for_kind = repo_path.clone();
        let tenant_id_for_kind = tenant_id.clone();
        let file_path_for_kind = file_path.clone();

        let kind = run_blocking(move || {
            git::GitFiles::path_kind(
                &repo_path_for_kind,
                &tenant_id_for_kind,
                &file_path_for_kind,
            )
        })
        .await?;

        kind == git::PathKind::Directory
    } else {
        false
    };

    let tenant_id_for_task = tenant_id.clone();
    let checkout_files = state.config.server.checkout_files;

    let (commit_sha, file_changes) = if recurse_directory {
        run_blocking(move || {
            git::GitFiles::delete_directory(
                &repo_path,
                &tenant_id_for_task,
                &file_path,
                message.as_deref(),
                &author.name,
                &author.email,
                checkout_files,
            )
        })
        .await?
    } else {
        run_blocking(move || {
            git::GitFiles::delete_file(
                &repo_path,
                &tenant_id_for_task,
                &file_path,
                message.as_deref(),
                &author.name,
                &author.email,
                checkout_files,
            )
        })
        .await?
    };

    // An empty change list means no commit was created (only reachable on the
    // recursive path, for a folder holding nothing this API represents), so
    // there is nothing to sync and no new objects to consolidate.
    if file_changes.is_empty() {
        tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "nothing to delete, no commit created");

        return Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))));
    }

    tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, file_count = file_changes.len(), "file deletion committed, enqueuing hook delivery");

    // Enqueued while the tenant write lock is still held, so per-tenant hook
    // order always matches commit order.
    // Announced to replicas under the same lock. Unlike the hook job
    // this is a latency hint rather than a source of truth: a replica
    // reacts by pulling, so a dropped announcement costs nothing but
    // the wait for its next reconcile.
    state
        .replication
        .repository_updated(&collection_id, &tenant_id, &commit_sha);

    state.hook_queue.enqueue(
        &lock_key,
        HookJob::new(
            collection_id,
            tenant_id,
            commit_sha.clone(),
            Utc::now(),
            file_changes,
        ),
    );

    state
        .maintenance
        .schedule(&lock_key, repo_path_for_maintenance, lock.clone());

    Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))))
}

/// POST /:collection_id/:tenant_id/files/*path/{move,reorder}
/// The two POST operations on a file path, dispatched on the URL suffix.
///
/// Axum cannot match a fixed suffix after a wildcard segment, so both are
/// registered on POST `/*path` and the suffix is enforced here. The body is
/// therefore taken as raw JSON and deserialised once the suffix has said which
/// operation it belongs to — the suffix decides, never the body's shape, so a
/// mistyped field can never turn one operation into the other.
pub async fn post_file(
    State(state): State<AppState>,
    Path((collection_id, tenant_id, raw_path)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    if let Some(from_path_raw) = raw_path.strip_suffix("/move") {
        return move_file(
            state,
            collection_id,
            tenant_id,
            from_path_raw,
            parse_body(body)?,
        )
        .await;
    }

    if let Some(file_path_raw) = raw_path.strip_suffix("/reorder") {
        return reorder_file(
            state,
            collection_id,
            tenant_id,
            file_path_raw,
            parse_body(body)?,
        )
        .await;
    }

    Err(AppError::InvalidPath {
        reason: "POST on a file path must end with /move or /reorder".to_string(),
    })
}

/// Deserialises an already-parsed JSON body into the request type the URL
/// suffix selected, reporting a malformed one as a `400` in this API's own
/// error shape rather than as an extractor rejection.
fn parse_body<T: DeserializeOwned>(body: Value) -> Result<T, AppError> {
    serde_json::from_value(body).map_err(|err| AppError::InvalidOperation {
        reason: format!("invalid request body: {}", err),
    })
}

/// POST /:collection_id/:tenant_id/files/*path/move
/// Moves/renames a file to a new path in a single atomic commit, fires a
/// single hook with both the old and new paths so the receiver can
/// correlate the rename without losing attached metadata.
///
/// With `allow_prefix_path_recurse: true` in the body the source may also name
/// a folder, in which case the whole folder is relocated in one commit and one
/// `file.moved` hook fires per file — every file keeping its own leaf name, so
/// downstream entity identity survives. Without the opt-in a folder source is
/// simply not a file and answers `404`.
async fn move_file(
    state: AppState,
    collection_id: String,
    tenant_id: String,
    from_path_raw: &str,
    body: MoveFileRequest,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    let allow_prefix_path_recurse = body.allow_prefix_path_recurse.unwrap_or(false);

    // Folders are naturally spelled with a trailing slash, so tolerate one on
    // both sides once folders are in scope at all.
    let (from_path, to_path) = if allow_prefix_path_recurse {
        (
            validate::file_or_folder_path(from_path_raw)?.to_string(),
            validate::file_or_folder_path(&body.destination)?.to_string(),
        )
    } else {
        (
            validate::file_path(from_path_raw)?.to_string(),
            validate::file_path(&body.destination)?.to_string(),
        )
    };

    // Only the destination is checked against the whitelist: files written
    // before the whitelist was configured must remain movable. With recursion
    // enabled the check is deferred until the source kind is known — a folder
    // destination carries no extension of its own, and the files inside keep
    // their leaf names, so there is nothing there for the whitelist to guard.
    if !allow_prefix_path_recurse {
        validate::file_extension(&to_path, state.config.limits.allowed_extensions.as_deref())?;
    }

    tracing::debug!(
        collection_id = %collection_id,
        tenant_id = %tenant_id,
        from_path = %from_path,
        to_path = %to_path,
        allow_prefix_path_recurse = allow_prefix_path_recurse,
        "handling move file request"
    );

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let lock_key = format!("{}/{}", collection_id, tenant_id);
    let lock = state.get_repo_lock(&lock_key);
    let _lock_guard = lock.lock().await;

    let MoveFileRequest {
        author,
        destination: _,
        message,
        allow_prefix_path_recurse: _,
    } = body;

    let repo_path_for_maintenance = repo_path.clone();

    // Which of the two operations to run is decided from HEAD's tree, under
    // the write lock, so the classification cannot go stale before the commit
    // it drives. The lookup is only paid for when the caller opted in.
    let recurse_directory = if allow_prefix_path_recurse {
        let repo_path_for_kind = repo_path.clone();
        let tenant_id_for_kind = tenant_id.clone();
        let from_path_for_kind = from_path.clone();

        let kind = run_blocking(move || {
            git::GitFiles::path_kind(
                &repo_path_for_kind,
                &tenant_id_for_kind,
                &from_path_for_kind,
            )
        })
        .await?;

        kind == git::PathKind::Directory
    } else {
        false
    };

    // The source turned out to be a file after all (or nothing at all), so
    // the destination is a file path and the whitelist applies as usual.
    if allow_prefix_path_recurse && !recurse_directory {
        validate::file_extension(&to_path, state.config.limits.allowed_extensions.as_deref())?;
    }

    let tenant_id_for_task = tenant_id.clone();
    let checkout_files = state.config.server.checkout_files;

    let (commit_sha, file_changes) = if recurse_directory {
        run_blocking(move || {
            git::GitFiles::move_directory(
                &repo_path,
                &tenant_id_for_task,
                &from_path,
                &to_path,
                message.as_deref(),
                &author.name,
                &author.email,
                checkout_files,
            )
        })
        .await?
    } else {
        run_blocking(move || {
            git::GitFiles::move_file(
                &repo_path,
                &tenant_id_for_task,
                &from_path,
                &to_path,
                message.as_deref(),
                &author.name,
                &author.email,
                checkout_files,
            )
        })
        .await?
    };

    // An empty change list means no commit was created (only reachable on the
    // recursive path, for a folder holding nothing this API represents), so
    // there is nothing to sync and no new objects to consolidate.
    if file_changes.is_empty() {
        tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "nothing to move, no commit created");

        return Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))));
    }

    tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, file_count = file_changes.len(), "file move committed, enqueuing hook delivery");

    // Enqueued while the tenant write lock is still held, so per-tenant hook
    // order always matches commit order.
    // Announced to replicas under the same lock. Unlike the hook job
    // this is a latency hint rather than a source of truth: a replica
    // reacts by pulling, so a dropped announcement costs nothing but
    // the wait for its next reconcile.
    state
        .replication
        .repository_updated(&collection_id, &tenant_id, &commit_sha);

    state.hook_queue.enqueue(
        &lock_key,
        HookJob::new(
            collection_id,
            tenant_id,
            commit_sha.clone(),
            Utc::now(),
            file_changes,
        ),
    );

    state
        .maintenance
        .schedule(&lock_key, repo_path_for_maintenance, lock.clone());

    Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))))
}

/// POST /:collection_id/:tenant_id/files/*path/reorder
/// Gives one file a numerical position inside its parent directory's file order
/// index, shifting the entries at and after that position down by one, and
/// fires one `order.updated` hook carrying the resulting order.
///
/// The index is materialised over the whole directory first: every sibling it
/// does not name yet is folded in at the rank a listing renders it with, so the
/// position the caller sent counts against the rows they were looking at rather
/// than against however few entries happen to be pinned. `implicit_order_default_index`
/// says where those siblings are folded in and carries the listing parameter's
/// meaning exactly — unset leaves them behind everything listed, `0` lifts them
/// above it — so a caller passes back whatever it rendered with. A parent with no
/// index yet gets one covering the directory; the caller explicitly asked for a
/// position, exactly as they would through `PUT /order`. A position past the end
/// is clamped to the tail, and asking for the arrangement the index already holds
/// is a no-op: no commit, no hook, HEAD's sha.
///
/// Hidden (dot-prefixed) siblings are left out of the materialised index unless
/// `implicit_allow_hidden_files: true` — an index the server generates should not
/// quietly pin a repository's metadata — though one the index already names is
/// kept, since positioning an unrelated file is no occasion to unpin it. The flag
/// is *required* when the positioned entry is itself hidden (`400` otherwise):
/// pinning a dot-file has to be asked for.
///
/// `position: -1` is the inverse: it drops the entry from the index, leaving it
/// implicitly ordered again (the file itself is untouched, and nothing is
/// materialised — unpinning one entry is no reason to pin every other one, so an
/// already-unlisted entry stays a no-op). That is the value the read route
/// reports for an unlisted file, so what a caller reads back is what it can send.
/// When it empties the index, the index is removed rather than stored empty and
/// the event is `order.deleted`.
///
/// With `allow_prefix_path: true` in the body the path may also name a folder,
/// positioning the folder itself among its siblings (an index interleaves files
/// and directories freely). Without the opt-in a folder path is simply not a
/// file and answers `404`. Nothing recurses either way: a folder's position is
/// one entry in one index, and its contents are untouched.
///
/// It commits through the same machinery as the order routes, so the change
/// arrives as an `order.updated` event on the parent directory rather than as a
/// `file.*` one — the entry itself is untouched.
async fn reorder_file(
    state: AppState,
    collection_id: String,
    tenant_id: String,
    entry_path_raw: &str,
    body: ReorderFileRequest,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let collection_id = validate::collection_id(&collection_id)?.to_string();
    let tenant_id = validate::tenant_id(&tenant_id)?.to_string();

    let allow_prefix_path = body.allow_prefix_path.unwrap_or(false);

    // Folders are naturally spelled with a trailing slash, so tolerate one
    // once folders are in scope at all.
    let entry_path = if allow_prefix_path {
        validate::file_or_folder_path(entry_path_raw)?
    } else {
        validate::file_path(entry_path_raw)?
    }
    .to_string();

    // Positions are indexes into a list, so `-1` is the only negative value
    // that means anything: it is what the read route reports for an unlisted
    // entry, and sending it back drops the entry from the index. Anything
    // further below zero is a caller bug.
    let position = match body.position {
        position if position >= 0 => git::OrderPosition::At(position as usize),

        order::UNLISTED_POSITION => git::OrderPosition::Unlisted,

        position => {
            return Err(AppError::InvalidOperation {
                reason: format!(
                    "position must be zero or greater, or {} to drop the entry from the index: {}",
                    order::UNLISTED_POSITION,
                    position
                ),
            })
        }
    };

    let implicit_allow_hidden_files = body.implicit_allow_hidden_files.unwrap_or(false);

    // Pinning a dot-file has to be asked for, so the flag that keeps hidden
    // siblings out of the generated index is *required* when the positioned
    // entry is itself hidden — one answer per request rather than a second flag
    // that could contradict this one. Judged on the sanitised leaf name alone,
    // so it costs no repository access. Only `At` pins anything: `-1` unpins,
    // which is the guardrail's own direction and needs no opt-in.
    if matches!(position, git::OrderPosition::At(_))
        && !implicit_allow_hidden_files
        && order::is_hidden(reserved::split_parent(&entry_path).1)
    {
        return Err(AppError::InvalidOperation {
            reason: format!(
                "entry is a hidden file; set implicit_allow_hidden_files to give it a position: {}",
                entry_path
            ),
        });
    }

    tracing::debug!(collection_id = %collection_id, tenant_id = %tenant_id, path = %entry_path, position = ?position, implicit_order_default_index = ?body.implicit_order_default_index, implicit_allow_hidden_files = implicit_allow_hidden_files, allow_prefix_path = allow_prefix_path, "handling reorder file request");

    let repo_path = state
        .config
        .server
        .repos_path
        .join(&collection_id)
        .join(&tenant_id);

    let lock_key = format!("{}/{}", collection_id, tenant_id);
    let lock = state.get_repo_lock(&lock_key);
    let _lock_guard = lock.lock().await;

    let ReorderFileRequest {
        author,
        position: _,
        implicit_order_default_index,
        implicit_allow_hidden_files: _,
        message,
        allow_prefix_path: _,
    } = body;

    let repo_path_for_maintenance = repo_path.clone();
    let tenant_id_for_task = tenant_id.clone();
    let checkout_files = state.config.server.checkout_files;

    let (commit_sha, change) = run_blocking(move || {
        git::GitOrder::reorder_entry(
            &repo_path,
            &tenant_id_for_task,
            &entry_path,
            position,
            implicit_order_default_index,
            implicit_allow_hidden_files,
            allow_prefix_path,
            message.as_deref(),
            &author.name,
            &author.email,
            checkout_files,
        )
    })
    .await?;

    // A `None` change means the index already gave the file that position: no
    // commit was created, so there is nothing to sync and no new objects for
    // maintenance to consolidate.
    let Some(change) = change else {
        tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "order unchanged, no commit created");

        return Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))));
    };

    tracing::debug!(tenant_id = %tenant_id, sha = %commit_sha, "order reorder committed, enqueuing hook delivery");

    // Enqueued while the tenant write lock is still held, so per-tenant hook
    // order always matches commit order. The change lands on the index's own
    // path, which is what `HookJob::new` classifies into an order event.
    // Announced to replicas under the same lock. Unlike the hook job
    // this is a latency hint rather than a source of truth: a replica
    // reacts by pulling, so a dropped announcement costs nothing but
    // the wait for its next reconcile.
    state
        .replication
        .repository_updated(&collection_id, &tenant_id, &commit_sha);

    state.hook_queue.enqueue(
        &lock_key,
        HookJob::new(
            collection_id,
            tenant_id,
            commit_sha.clone(),
            Utc::now(),
            vec![change],
        ),
    );

    state
        .maintenance
        .schedule(&lock_key, repo_path_for_maintenance, lock.clone());

    Ok((StatusCode::OK, Json(json!({ "commit_sha": commit_sha }))))
}
