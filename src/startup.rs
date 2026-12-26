//! The per-job remote-checks sequence (`PLAN.md` §5 steps 3-10, `scratch/JOBS-DESIGN.md`'s
//! "Startup moves into the job loop"): version-gate both servers, validate the shared
//! link's own settings, check the import API key's permissions, resolve the target album,
//! and log a summary — everything one job needs before it can build a
//! [`crate::sync::SyncContext`] and start running.
//!
//! This is **not** a once-per-process step. [`run_startup`] is called from
//! `job::JobRunner::tick`, lazily, once per job — on that job's first tick, and again on any
//! later tick after a previous attempt failed — never on a tick that already has a working
//! [`crate::sync::SyncContext`]. A failure here is an ordinary `Err`, not a process exit: one
//! friend's expired share link must not touch any other job, so it's the caller (`job.rs`,
//! then `scheduler::run`) that decides to log it and retry on the job's next tick, not this
//! module or `main.rs`.
//!
//! Steps 1 ("parse config; validate") and 2 ("set the log level") are still deliberately
//! *not* here: they're one-shot, process-global side effects (`clap::Parser::parse` reads
//! real argv/env, and the log threshold is process-wide) that can't be meaningfully unit
//! tested, so `main.rs` does them directly, once, before any job starts. Everything from
//! step 3 onward — parsing `export_album_url`, both version gates, the shared-link
//! assertions, the permission check, and album resolution — runs again for every job, and
//! again on every retried attempt. [`run_startup`] is the orchestrating async function
//! `job::JobRunner::tick` calls; everything else in this module is a smaller piece it
//! composes, each independently unit tested below.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use chrono::{DateTime, Utc};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::cache::ContentHashCache;
use crate::config::Job;
use crate::immich::export::{ExportClient, ExportError, ExportSource, LoginOutcome};
use crate::immich::import::ImportClient;
use crate::immich::proxy::ProxyClient;
use crate::immich::{Version, dto};
use crate::retry::RetryPolicy;
use crate::sync::SyncContext;
use crate::{info, warn};

// ---------------------------------------------------------------------------------------
// Version gates (§5 steps 4 and 7)
// ---------------------------------------------------------------------------------------

/// The export instance's sharing API this tool depends on (bulk asset metadata via
/// `POST /search/metadata`, per `PLAN.md` §1's "Decisions" table) changed in v3.0.3; older
/// servers can't enumerate album checksums in bulk at all.
pub const EXPORT_MIN_VERSION: Version = Version {
    major: 3,
    minor: 0,
    patch: 3,
};

/// The import-side calls this tool makes need at least v3.0.0 (`PLAN.md` §5 step 7).
pub const IMPORT_MIN_VERSION: Version = Version {
    major: 3,
    minor: 0,
    patch: 0,
};

/// §5 step 4 (E1): require the export instance to be at least [`EXPORT_MIN_VERSION`],
/// naming the *detected* version in the failure message (not just the requirement) so the
/// operator doesn't have to go look it up themselves.
pub fn check_export_version(version: Version) -> anyhow::Result<()> {
    if version < EXPORT_MIN_VERSION {
        anyhow::bail!(
            "the export instance (EXPORT_ALBUM_URL) is running Immich v{version}, but this tool \
             requires v{EXPORT_MIN_VERSION} or newer: the shared-link API this tool depends on to \
             enumerate an album's assets in bulk changed in v3.0.3. Ask the export instance's \
             owner to upgrade it, or point EXPORT_ALBUM_URL at a newer instance."
        );
    }
    Ok(())
}

/// §5 step 7 (I1): require the import instance to be at least [`IMPORT_MIN_VERSION`],
/// naming the detected version.
pub fn check_import_version(version: Version) -> anyhow::Result<()> {
    if version < IMPORT_MIN_VERSION {
        anyhow::bail!(
            "the import instance (IMPORT_SERVER_URL) is running Immich v{version}, but this tool \
             requires v{IMPORT_MIN_VERSION} or newer. Upgrade the import instance."
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Shared-link assertions (§5 step 6, E3)
// ---------------------------------------------------------------------------------------

/// What [`assert_shared_link`] captures from a passing shared link — everything the rest of
/// startup (and the final summary) needs from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportAlbumInfo {
    pub album_id: Uuid,
    pub album_name: String,
    pub asset_count: u64,
    /// `true` when `expiresAt` is set and within [`EXPIRY_WARNING_DAYS`] of `now` — already
    /// logged at `warn` by this function; carried on the result too so a caller (and this
    /// module's own tests) can observe it without scraping log output.
    pub expiring_soon: bool,
}

/// How many days out from expiry `PLAN.md` §5 step 6 wants a warning.
const EXPIRY_WARNING_DAYS: i64 = 7;

/// `SharedLinkType`'s wire spelling, for actionable error/log text (the derived `Debug`
/// would print `Individual`/`Unrecognized`, not the `INDIVIDUAL` an operator would recognise
/// from the Immich UI or API docs). Mirrors `sync.rs`'s `status_str` helper.
fn shared_link_type_str(t: dto::SharedLinkType) -> &'static str {
    match t {
        dto::SharedLinkType::Album => "ALBUM",
        dto::SharedLinkType::Individual => "INDIVIDUAL",
        dto::SharedLinkType::Unrecognized => "UNRECOGNIZED",
    }
}

/// §5 step 6 (E3): asserts every property `PLAN.md` requires of the shared link, each with
/// its own actionable message, then captures the album fields the rest of startup needs.
/// Order matters here — `type == ALBUM` is checked first since none of the later assertions
/// (which all assume an album exists) make sense otherwise.
pub fn assert_shared_link(
    link: &dto::SharedLinkResponseDto,
    now: DateTime<Utc>,
) -> anyhow::Result<ExportAlbumInfo> {
    if link.r#type != dto::SharedLinkType::Album {
        anyhow::bail!(
            "EXPORT_ALBUM_URL points at a {} share link, not an album link; an individual-asset \
             share link has no album to mirror. On the export instance, create an album share \
             link instead and update EXPORT_ALBUM_URL to point at it.",
            shared_link_type_str(link.r#type)
        );
    }

    let album = link.album.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "the shared link reports type ALBUM but its response carries no album; this looks \
             like a server-side inconsistency on the export instance, not something fixable by \
             changing configuration here"
        )
    })?;

    if !link.allow_download {
        anyhow::bail!(
            "the shared link has \"Allow download\" turned off, so every asset download will \
             fail. On the export instance, edit the share link and enable \"Allow download\"."
        );
    }

    let mut expiring_soon = false;
    if let Some(expires_at) = link.expires_at {
        if expires_at <= now {
            anyhow::bail!(
                "the shared link expired at {expires_at} (now is {now}). On the export instance, \
                 create a new share link (or extend this one's expiry), then update \
                 EXPORT_ALBUM_URL."
            );
        }
        let remaining = expires_at - now;
        if remaining <= chrono::Duration::days(EXPIRY_WARNING_DAYS) {
            warn!(
                "the export shared link expires soon; renew it on the export instance before it \
                 does, or syncing will silently stop working expires_at={expires_at} \
                 remaining_days={}",
                remaining.num_days()
            );
            expiring_soon = true;
        }
    }

    Ok(ExportAlbumInfo {
        album_id: album.id,
        album_name: album.album_name.clone(),
        asset_count: album.asset_count,
        expiring_soon,
    })
}

// ---------------------------------------------------------------------------------------
// API key permission check (§5 step 8, I2)
// ---------------------------------------------------------------------------------------

/// §5 step 8 (I2): requires `required` ⊆ the key's own permissions (or the `all` wildcard —
/// see [`dto::ApiKeyResponseDto::missing_permissions`]), failing with *exactly* the missing
/// permissions named, never a generic "insufficient permissions". `required` is
/// [`dto::REQUIRED_PERMISSIONS`] plus, for a job that configures at least one tag,
/// [`dto::TAG_PERMISSIONS`] — see [`required_permissions_for`] — so a job with no tags
/// configured never has to grant `tag.create`/`tag.asset` just to run.
pub fn check_api_key_permissions(
    key: &dto::ApiKeyResponseDto,
    required: &[&'static str],
) -> anyhow::Result<()> {
    let missing = key.missing_permissions(required);
    if !missing.is_empty() {
        anyhow::bail!(
            "IMPORT_API_KEY is missing the following permission(s): {}. On the import instance, \
             edit the API key and grant them (or use a key with the \"all\" wildcard).",
            missing.join(", ")
        );
    }
    Ok(())
}

/// The exact permission set [`check_api_key_permissions`] requires for `job`:
/// [`dto::REQUIRED_PERMISSIONS`] always, plus [`dto::TAG_PERMISSIONS`] only when the job
/// configures at least one tag — tagging is entirely optional, so a job that doesn't use it
/// should never be forced to grant `tag.create`/`tag.asset` on its API key.
fn required_permissions_for(job: &Job) -> Vec<&'static str> {
    let mut required = dto::REQUIRED_PERMISSIONS.to_vec();
    if !job.tags.is_empty() {
        required.extend(dto::TAG_PERMISSIONS);
    }
    required
}

// ---------------------------------------------------------------------------------------
// Tag resolution (create-or-get, once per job)
// ---------------------------------------------------------------------------------------

/// Resolves `job.tags` (already trimmed, deduplicated, and merged with the top-level default
/// — see `config::merge_tags`) into their import-side ids, creating whatever doesn't already
/// exist: `PUT /tags` is create-or-get by value, so this is a single request regardless of
/// how many of the names are new versus already present. A job that configures no tags
/// short-circuits to an empty `Vec` without making any call at all — the common case, and
/// also what lets a job with no `tag.*` permission on its API key run untouched.
///
/// A name the response doesn't resolve is **not** fatal to startup: only `warn!`ed and left
/// out of the returned ids (never retried until the job's next remote-checks attempt, same
/// as everything else `run_startup` does). The spec documents `PUT /tags`'s request/response
/// shape but not its exact behaviour for a name that already exists — if it turns out to
/// only echo back newly *created* tags rather than every one requested, a hard failure here
/// would permanently break every job with a pre-existing tag, on every restart. A job that
/// syncs but silently skips one bad/unresolved tag name is strictly better than a job that
/// never runs at all.
async fn resolve_tags(import: &ImportClient, tags: &[String]) -> anyhow::Result<Vec<Uuid>> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }

    let resolved = import
        .upsert_tags(tags)
        .await
        .context("failed to create/resolve the configured tags (PUT /tags)")?;
    let by_value: HashMap<&str, Uuid> = resolved
        .iter()
        .map(|tag| (tag.value.as_str(), tag.id))
        .collect();

    let mut ids = Vec::with_capacity(tags.len());
    for name in tags {
        match by_value.get(name.as_str()) {
            Some(id) => ids.push(*id),
            None => warn!(
                "the import instance's response to PUT /tags did not include a resolved tag \
                 for {name:?}, even though it was in the request; this tag will not be applied \
                 this run"
            ),
        }
    }
    Ok(ids)
}

// ---------------------------------------------------------------------------------------
// Startup summary (§5 step 10)
// ---------------------------------------------------------------------------------------

/// Everything `PLAN.md` §5 step 10 wants logged once a job's checks succeed. Returned (not
/// just logged) so `job.rs` and this module's own integration test can inspect it directly
/// rather than scraping log output.
///
/// No cache field here: the content-hash cache is one process-wide resource, not a per-job
/// one (`scratch/JOBS-DESIGN.md`), so its status is logged once from `main.rs` via
/// [`cache_summary`] instead of being repeated in every job's summary.
#[derive(Debug, Clone)]
pub struct StartupSummary {
    /// `None` when the share is served by immich-public-proxy, which hides the export
    /// instance's version (as it does the link's id and expiry, and the album's name).
    pub export_version: Option<Version>,
    pub import_version: Version,
    pub share_link_id: Option<Uuid>,
    /// `ALBUM`/`INDIVIDUAL` from the Immich API, or `immich-public-proxy`.
    pub share_link_type: &'static str,
    pub share_link_expires_at: Option<DateTime<Utc>>,
    pub source_album_name: Option<String>,
    pub source_asset_count: u64,
    pub target_album_name: String,
    pub target_album_id: Uuid,
    pub interval: std::time::Duration,
    pub concurrency: u32,
    /// The job's fully resolved tags (top-level default merged with the job's own, per
    /// `config::merge_tags`) — empty when the job doesn't tag anything.
    pub tags: Vec<String>,
}

/// Renders the process-wide `cache=…` startup line: `cache=disabled` when `CACHE_DIR` is
/// unset, or `cache=<dir> entries=<n>` when it's open and loaded. `main.rs` logs this once,
/// itself, rather than each job repeating it — see [`StartupSummary`]'s doc comment.
pub fn cache_summary(cache: &ContentHashCache, dir: Option<&std::path::Path>) -> String {
    match dir {
        Some(dir) => format!("cache={} entries={}", dir.display(), cache.entry_count()),
        None => "cache=disabled".to_owned(),
    }
}

impl StartupSummary {
    /// Emits the single `info`-level "startup complete" line `PLAN.md` §5 step 10 asks for.
    /// Logged from inside a `log::with_job` scope (`job.rs`), so it carries `job=<name>`
    /// like every other line that job produces.
    pub fn log(&self) {
        let unknown = || "unknown".to_owned();
        let expires_at = match (self.share_link_expires_at, self.export_version) {
            (Some(t), _) => t.to_rfc3339(),
            (None, Some(_)) => "never".to_owned(),
            (None, None) => unknown(),
        };
        let export_version = self.export_version.map_or_else(unknown, |v| v.to_string());
        let share_link_id = self.share_link_id.map_or_else(unknown, |id| id.to_string());
        let source_album_name = self.source_album_name.as_deref().unwrap_or("unknown");
        info!(
            // Field labels use the same export/import vocabulary as the environment
            // variables an operator configured, so a log line and the config it came from
            // name the same thing the same way. (The struct's own fields keep the
            // source/target role names — they describe the data flow, not the config.)
            "startup complete export_version={} import_version={} share_link_id={} \
             share_link_type={} share_link_expires_at={expires_at} export_album={:?} \
             export_asset_count={} import_album={:?} import_album_id={} interval={} \
             concurrency={} tags={:?}",
            export_version,
            self.import_version,
            share_link_id,
            self.share_link_type,
            source_album_name,
            self.source_asset_count,
            self.target_album_name,
            self.target_album_id,
            humantime::format_duration(self.interval),
            self.concurrency,
            self.tags
        );
    }
}

// ---------------------------------------------------------------------------------------
// Orchestration (§5 steps 3-10)
// ---------------------------------------------------------------------------------------

/// Everything [`run_startup`] hands back to `main.rs`: a fully wired [`SyncContext`] ready
/// for the scheduler to call [`SyncContext::run_once`] on, plus the summary that was just
/// logged (exposed for tests and any future caller that wants it, not because `main.rs`
/// needs to do anything further with it).
pub struct StartupOutcome {
    pub sync: SyncContext,
    pub summary: StartupSummary,
}

/// Runs `PLAN.md` §5 steps 3 through 10 in order, each with its own actionable failure
/// message (naming the env var or the remote-side setting to change, never a bare
/// propagated HTTP error) — see the individual step functions above for the exact wording.
/// `Err` here is **not** process-fatal: it is called from `job::JobRunner::tick`, which
/// leaves its `SyncContext` unset on failure so the next tick retries it — see this module's
/// top-level doc comment. Only `main.rs` failing to build the process-wide cache or
/// semaphore before any job starts is still fatal to the whole process.
///
/// `cache`, `transfers`, `transfer_concurrency`, and `tmp_dir` are all process-level
/// resources/settings (`scratch/JOBS-DESIGN.md`'s `Settings::globals`), not `Job` fields —
/// `main.rs` builds/reads them once and `job::JobRunner` passes the same values into every
/// `run_startup` call for its job, rather than this function building its own or reaching
/// into a config type that doesn't exist per job. Only `interval` and the two timeouts come
/// from `job` itself.
// The immich-public-proxy fallback in step 4 pushes this just past clippy's line limit;
// splitting the step sequence across functions would only make it harder to follow.
#[allow(clippy::too_many_lines)]
pub async fn run_startup(
    job: &Job,
    cache: Arc<ContentHashCache>,
    transfers: Arc<Semaphore>,
    transfer_concurrency: u32,
    tmp_dir: Option<std::path::PathBuf>,
) -> anyhow::Result<StartupOutcome> {
    // Step 3 — parse export_album_url.
    let (export_api_base, share_ref) = crate::share_url::parse_share_url(&job.export_album_url)
        .context("failed to parse export_album_url")?;
    // Captured now, before `export_api_base` moves into `ExportClient::new` below: this is
    // the cache namespace key `scratch/JOBS-DESIGN.md` specifies (the normalized export API
    // base URL, as an opaque string).
    let export_instance = export_api_base.to_string();

    let retry_policy = RetryPolicy::default();
    let export = ExportClient::new(
        export_api_base.clone(),
        share_ref.clone(),
        job.request_timeout,
        job.transfer_timeout,
        retry_policy.clone(),
    )
    .context("failed to build the export-side HTTP client")?;

    // Step 4 — E1: export server version gate. A share link whose server has no Immich API
    // behind it may be served by immich-public-proxy instead, so that is tried next.
    let export_version = match export.server_version().await {
        Ok(version) => version,
        Err(immich_err) => {
            let proxy = ProxyClient::new(
                &export_api_base,
                share_ref,
                job.export_album_password.clone(),
                job.request_timeout,
                job.transfer_timeout,
                retry_policy.clone(),
            )?;
            return match proxy.list_assets().await {
                Ok(assets) => {
                    run_proxy_startup(
                        job,
                        proxy,
                        assets.len(),
                        cache,
                        transfers,
                        transfer_concurrency,
                        tmp_dir,
                        retry_policy,
                    )
                    .await
                }
                Err(proxy_err) if proxy_err.is_definitely_proxy() => {
                    Err(anyhow::Error::new(proxy_err)
                        .context("export_album_url is served by immich-public-proxy"))
                }
                Err(proxy_err) => Err(anyhow::Error::new(immich_err).context(format!(
                    "failed to reach the export instance's GET /server/version, and \
                     export_album_url does not look like an immich-public-proxy share either \
                     ({})",
                    crate::format_error_chain_dyn(&proxy_err)
                ))),
            };
        }
    };
    info!("export server version {export_version}");
    check_export_version(export_version)?;

    // Step 5 — E2: shared-link password login, only if one is configured.
    if let Some(password) = &job.export_album_password {
        match export.login(password).await {
            Ok(LoginOutcome::LoggedIn) => info!("logged in to the export shared link"),
            // `NotPasswordProtected` already warns inside `ExportClient::login` itself.
            Ok(LoginOutcome::NotPasswordProtected) => {}
            Err(ExportError::WrongPassword) => {
                anyhow::bail!(
                    "the export instance rejected export_album_password with 401 Unauthorized: \
                     either the password is wrong, or export_album_url's key/slug itself is \
                     invalid. Double check both."
                );
            }
            Err(err) => return Err(err).context("shared-link login failed"),
        }
    }

    // Step 6 — E3: the shared link's own metadata, then every §5-step-6 assertion.
    let link = export
        .shared_link_me()
        .await
        .context("failed to fetch the shared link's own metadata (GET /shared-links/me)")?;
    let album_info = assert_shared_link(&link, Utc::now())?;

    let ImportSide {
        import,
        import_version,
        target_album,
        tag_ids,
    } = connect_import(job, &retry_policy).await?;

    // Step 10 — summary.
    let summary = StartupSummary {
        export_version: Some(export_version),
        import_version,
        share_link_id: Some(link.id),
        share_link_type: shared_link_type_str(link.r#type),
        share_link_expires_at: link.expires_at,
        source_album_name: Some(album_info.album_name),
        source_asset_count: album_info.asset_count,
        target_album_name: target_album.album_name,
        target_album_id: target_album.id,
        interval: job.interval,
        concurrency: transfer_concurrency,
        tags: job.tags.clone(),
    };
    summary.log();

    let sync = SyncContext::new(
        export,
        import,
        album_info.album_id,
        target_album.id,
        export_instance,
        transfer_concurrency,
        job.transfer_timeout,
        retry_policy,
        cache,
        transfers,
        tmp_dir,
        tag_ids,
    );

    Ok(StartupOutcome { sync, summary })
}

/// The import side of a job, as [`connect_import`] leaves it.
struct ImportSide {
    import: ImportClient,
    import_version: Version,
    target_album: dto::AlbumResponseDto,
    tag_ids: Vec<Uuid>,
}

/// §5 steps 7-9b, shared by both export backends: build the import client, gate its
/// version, check the API key's permissions, resolve the target album and the tags.
async fn connect_import(job: &Job, retry_policy: &RetryPolicy) -> anyhow::Result<ImportSide> {
    let import = ImportClient::new(
        job.import_api_base()?,
        &job.import_api_key,
        job.request_timeout,
        job.transfer_timeout,
        retry_policy.clone(),
    )
    .context("failed to build the import-side HTTP client")?;

    // Step 7 — I1: import server version gate.
    let import_version = import
        .server_version()
        .await
        .context("failed to reach the import instance's GET /server/version")?;
    info!("import server version {import_version}");
    check_import_version(import_version)?;

    // Step 8 — I2: API key permission check. `tag.create`/`tag.asset` are only demanded of a
    // job that actually configures at least one tag — see `required_permissions_for`.
    let api_key = import
        .get_api_key()
        .await
        .context("failed to fetch the import API key's own permissions (GET /api-keys/me)")?;
    check_api_key_permissions(&api_key, &required_permissions_for(job))?;

    // Step 9 — I3: resolve import_album. `ImportError`'s own messages (album-not-found by
    // id, by name with the available albums listed, or ambiguous-name with the matching
    // ids) are already exactly the actionable text §5 step 9 asks for — nothing to add.
    let target_album = import.resolve_album(&job.import_album_ref()).await?;

    // Step 9b — resolve (and create, if needed) the job's configured tags. A no-op (no
    // call, empty result) for a job with no tags. Not part of `PLAN.md`'s original numbered
    // steps, but slots in naturally right after album resolution — both are "resolve
    // something on the import side that every sync run will need the id of".
    let tag_ids = resolve_tags(&import, &job.tags).await?;

    Ok(ImportSide {
        import,
        import_version,
        target_album,
        tag_ids,
    })
}

/// The rest of [`run_startup`] once `export_album_url` turned out to be served by
/// immich-public-proxy (whose gallery page, listing `asset_count` assets, was just read):
/// there is no version, link metadata or album id to check on that side, so only the
/// import side's steps remain.
#[allow(clippy::too_many_arguments)]
async fn run_proxy_startup(
    job: &Job,
    proxy: ProxyClient,
    asset_count: usize,
    cache: Arc<ContentHashCache>,
    transfers: Arc<Semaphore>,
    transfer_concurrency: u32,
    tmp_dir: Option<std::path::PathBuf>,
    retry_policy: RetryPolicy,
) -> anyhow::Result<StartupOutcome> {
    info!(
        "export_album_url is served by immich-public-proxy; its assets carry no checksums, so \
         each is downloaded once to learn it"
    );
    if !cache.is_enabled() {
        warn!(
            "CACHE_DIR is not set: without the content-hash cache, every run downloads the \
             whole immich-public-proxy album again"
        );
    }

    let ImportSide {
        import,
        import_version,
        target_album,
        tag_ids,
    } = connect_import(job, &retry_policy).await?;

    let summary = StartupSummary {
        export_version: None,
        import_version,
        share_link_id: None,
        share_link_type: "immich-public-proxy",
        share_link_expires_at: None,
        source_album_name: None,
        source_asset_count: u64::try_from(asset_count).unwrap_or(u64::MAX),
        target_album_name: target_album.album_name,
        target_album_id: target_album.id,
        interval: job.interval,
        concurrency: transfer_concurrency,
        tags: job.tags.clone(),
    };
    summary.log();

    let export_instance = proxy.instance();
    let sync = SyncContext::from_source(
        ExportSource::Proxy(proxy),
        import,
        target_album.id,
        export_instance,
        transfer_concurrency,
        job.transfer_timeout,
        retry_policy,
        cache,
        transfers,
        tmp_dir,
        tag_ids,
    );

    Ok(StartupOutcome { sync, summary })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    use crate::config::Secret;

    /// A minimal, valid `Job` for `run_startup` tests below — every field required fields
    /// filled with a placeholder, callers override what they care about.
    fn test_job(export_album_url: &str, import_server_url: &str, import_album: &str) -> Job {
        Job {
            name: "default".to_owned(),
            export_album_url: export_album_url.to_owned(),
            export_album_password: None,
            import_server_url: import_server_url.to_owned(),
            import_api_key: Secret::from_str("test-api-key").unwrap(),
            import_album: import_album.to_owned(),
            interval: std::time::Duration::from_secs(3600),
            request_timeout: std::time::Duration::from_secs(30),
            transfer_timeout: std::time::Duration::from_secs(30 * 60),
            tags: Vec::new(),
        }
    }

    // ---- version gates -------------------------------------------------------------------

    fn version(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
        }
    }

    #[test]
    fn export_version_accepts_the_minimum_and_newer() {
        assert!(check_export_version(version(3, 0, 3)).is_ok());
        assert!(check_export_version(version(3, 1, 0)).is_ok());
    }

    #[test]
    fn export_version_rejects_older() {
        assert!(check_export_version(version(3, 0, 2)).is_err());
        assert!(check_export_version(version(2, 7, 5)).is_err());
    }

    #[test]
    fn import_version_accepts_the_minimum_and_newer() {
        assert!(check_import_version(version(3, 0, 0)).is_ok());
        assert!(check_import_version(version(3, 1, 0)).is_ok());
    }

    #[test]
    fn import_version_rejects_older() {
        assert!(check_import_version(version(2, 9, 9)).is_err());
    }

    // ---- shared-link assertions ------------------------------------------------------------

    fn base_link(now: DateTime<Utc>) -> dto::SharedLinkResponseDto {
        let _ = now;
        dto::SharedLinkResponseDto {
            id: Uuid::from_u128(1),
            r#type: dto::SharedLinkType::Album,
            album: Some(dto::AlbumResponseDto {
                id: Uuid::from_u128(2),
                album_name: "Holiday 2026".to_owned(),
                asset_count: 5,
            }),
            allow_download: true,
            allow_upload: false,
            show_metadata: true,
            expires_at: None,
        }
    }

    #[test]
    fn wrong_link_type_is_rejected() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.r#type = dto::SharedLinkType::Individual;

        assert!(assert_shared_link(&link, now).is_err());
    }

    #[test]
    fn album_type_with_no_album_is_rejected() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.album = None;

        assert!(assert_shared_link(&link, now).is_err());
    }

    #[test]
    fn allow_download_false_is_rejected() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.allow_download = false;

        assert!(assert_shared_link(&link, now).is_err());
    }

    #[test]
    fn expired_link_is_rejected() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.expires_at = Some(now - chrono::Duration::days(1));

        assert!(assert_shared_link(&link, now).is_err());
    }

    #[test]
    fn link_expiring_in_three_days_warns_but_does_not_fail() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.expires_at = Some(now + chrono::Duration::days(3));

        let info = assert_shared_link(&link, now).expect("must succeed, only a warning");
        assert!(info.expiring_soon);
    }

    #[test]
    fn link_expiring_in_thirty_days_is_not_flagged() {
        let now = Utc::now();
        let mut link = base_link(now);
        link.expires_at = Some(now + chrono::Duration::days(30));

        let info = assert_shared_link(&link, now).unwrap();
        assert!(!info.expiring_soon);
    }

    #[test]
    fn link_with_no_expiry_is_never_flagged() {
        let now = Utc::now();
        let link = base_link(now);

        let info = assert_shared_link(&link, now).unwrap();
        assert!(!info.expiring_soon);
    }

    #[test]
    fn passing_link_captures_album_fields() {
        let now = Utc::now();
        let link = base_link(now);

        let info = assert_shared_link(&link, now).unwrap();
        assert_eq!(info.album_id, Uuid::from_u128(2));
        assert_eq!(info.album_name, "Holiday 2026");
        assert_eq!(info.asset_count, 5);
    }

    // ---- permission check -------------------------------------------------------------------

    fn api_key(permissions: Vec<String>) -> dto::ApiKeyResponseDto {
        dto::ApiKeyResponseDto {
            id: Uuid::from_u128(3),
            name: "sync-key".to_owned(),
            permissions,
        }
    }

    #[test]
    fn permission_check_passes_with_the_exact_required_set() {
        let key = api_key(
            dto::REQUIRED_PERMISSIONS
                .iter()
                .map(ToString::to_string)
                .collect(),
        );
        assert!(check_api_key_permissions(&key, &dto::REQUIRED_PERMISSIONS).is_ok());
    }

    #[test]
    fn permission_check_passes_with_the_all_wildcard() {
        let key = api_key(vec![dto::PERMISSION_ALL.to_owned()]);
        assert!(check_api_key_permissions(&key, &dto::REQUIRED_PERMISSIONS).is_ok());
    }

    /// Which permissions come back as missing is `ApiKeyResponseDto::missing_permissions`'s
    /// job and is tested exhaustively in `dto.rs`; all this function adds is turning a
    /// non-empty result into an error.
    #[test]
    fn permission_check_fails_when_a_permission_is_missing() {
        let key = api_key(vec![dto::PERMISSION_ASSET_UPLOAD.to_owned()]);
        assert!(check_api_key_permissions(&key, &dto::REQUIRED_PERMISSIONS).is_err());
    }

    #[test]
    fn required_permissions_for_a_job_with_no_tags_excludes_tag_permissions() {
        let job = test_job(
            "https://export.example.com",
            "https://import.example.com",
            "album",
        );
        let required = required_permissions_for(&job);
        assert!(!required.contains(&dto::PERMISSION_TAG_CREATE));
        assert!(!required.contains(&dto::PERMISSION_TAG_ASSET));
    }

    #[test]
    fn required_permissions_for_a_job_with_tags_includes_tag_permissions() {
        let mut job = test_job(
            "https://export.example.com",
            "https://import.example.com",
            "album",
        );
        job.tags = vec!["Family".to_owned()];
        let required = required_permissions_for(&job);
        assert!(required.contains(&dto::PERMISSION_TAG_CREATE));
        assert!(required.contains(&dto::PERMISSION_TAG_ASSET));
    }

    // ---- run_startup end-to-end (real in-process HTTP, not a mock) --------------------------

    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::Json;
    use axum::Router;
    use axum::extract::Path;
    use axum::routing::get;
    use serde_json::json;

    use crate::immich::test_support::spawn_test_server;

    fn export_app() -> Router {
        Router::new()
            .route(
                "/server/version",
                get(|| async {
                    Json(json!({"major": 3, "minor": 1, "patch": 0, "prerelease": null}))
                }),
            )
            .route(
                "/shared-links/me",
                get(|| async {
                    Json(json!({
                        "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6",
                        "type": "ALBUM",
                        "album": {
                            "id": "9c858901-8a57-4791-81fe-4c455b099bc9",
                            "albumName": "Holiday 2026",
                            "assetCount": 5
                        },
                        "allowDownload": true,
                        "allowUpload": false,
                        "showMetadata": true,
                        "expiresAt": null
                    }))
                }),
            )
    }

    fn import_app() -> Router {
        Router::new()
            .route(
                "/server/version",
                get(|| async {
                    Json(json!({"major": 3, "minor": 1, "patch": 0, "prerelease": null}))
                }),
            )
            .route(
                "/api-keys/me",
                get(|| async {
                    Json(json!({
                        "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6",
                        "name": "sync-key",
                        "permissions": dto::REQUIRED_PERMISSIONS,
                        "createdAt": "2024-01-01T00:00:00.000Z",
                        "updatedAt": "2024-01-01T00:00:00.000Z"
                    }))
                }),
            )
            .route(
                "/albums/{id}",
                get(|Path(id): Path<String>| async move {
                    Json(json!({"id": id, "albumName": "My Family Photos", "assetCount": 0}))
                }),
            )
    }

    /// [`import_app`] plus a `PUT /tags` route (create-or-get by value, echoing back every
    /// requested name except `unresolved_name` — if given — with a fabricated id) and
    /// `tag.create`/`tag.asset` added to the permission set — used only by the
    /// tags-specific `run_startup` tests below. Hands back a call counter so a test can
    /// assert `PUT /tags` was hit exactly once.
    fn import_app_with_tags(unresolved_name: Option<&'static str>) -> (Router, Arc<AtomicU32>) {
        let calls = Arc::new(AtomicU32::new(0));
        let calls_for_handler = calls.clone();
        let app = Router::new()
            .route(
                "/server/version",
                get(|| async {
                    Json(json!({"major": 3, "minor": 1, "patch": 0, "prerelease": null}))
                }),
            )
            .route(
                "/api-keys/me",
                get(|| async {
                    let mut permissions: Vec<&str> = dto::REQUIRED_PERMISSIONS.to_vec();
                    permissions.extend(dto::TAG_PERMISSIONS);
                    Json(json!({
                        "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6",
                        "name": "sync-key",
                        "permissions": permissions,
                        "createdAt": "2024-01-01T00:00:00.000Z",
                        "updatedAt": "2024-01-01T00:00:00.000Z"
                    }))
                }),
            )
            .route(
                "/albums/{id}",
                get(|Path(id): Path<String>| async move {
                    Json(json!({"id": id, "albumName": "My Family Photos", "assetCount": 0}))
                }),
            )
            .route(
                "/tags",
                axum::routing::put(move |Json(body): Json<serde_json::Value>| {
                    let calls = calls_for_handler.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let names = body["tags"].as_array().cloned().unwrap_or_default();
                        let results: Vec<_> = names
                            .iter()
                            .enumerate()
                            .filter(|(_, name)| name.as_str() != unresolved_name)
                            .map(|(i, name)| {
                                json!({
                                    "id": Uuid::from_u128(i as u128 + 1).to_string(),
                                    "name": name,
                                    "value": name,
                                    "createdAt": "2024-01-01T00:00:00.000Z",
                                    "updatedAt": "2024-01-01T00:00:00.000Z"
                                })
                            })
                            .collect();
                        Json(results)
                    }
                }),
            );
        (app, calls)
    }

    #[tokio::test]
    async fn run_startup_resolves_and_creates_configured_tags() {
        let (export_base, _export_server) =
            spawn_test_server(Router::new().nest("/api", export_app())).await;
        let (import_app, tag_calls) = import_app_with_tags(None);
        let (import_base, _import_server) =
            spawn_test_server(Router::new().nest("/api", import_app)).await;

        let target_album_id = "8a5e1e2b-2222-4444-8888-aaaaaaaaaaaa";
        let mut job = test_job(
            &format!("{export_base}share/testkey"),
            import_base.as_str(),
            target_album_id,
        );
        job.tags = vec!["Family".to_owned(), "Holiday".to_owned()];

        let outcome = run_startup(
            &job,
            Arc::new(ContentHashCache::disabled()),
            Arc::new(Semaphore::new(4)),
            4,
            None,
        )
        .await
        .expect("startup should succeed");

        assert_eq!(
            outcome.summary.tags,
            vec!["Family".to_owned(), "Holiday".to_owned()]
        );
        assert_eq!(
            tag_calls.load(Ordering::SeqCst),
            1,
            "PUT /tags must be called exactly once at startup"
        );
    }

    /// Regression test: `PUT /tags` not echoing back one of the requested names (e.g. because
    /// it only returns newly *created* tags, not ones that already existed — the spec doesn't
    /// pin this down either way) must not brick the job forever. See `resolve_tags`'s doc
    /// comment for why this is a `warn!` and a skipped tag, not a fatal startup error.
    #[tokio::test]
    async fn run_startup_still_succeeds_when_a_tag_is_not_resolved() {
        let (export_base, _export_server) =
            spawn_test_server(Router::new().nest("/api", export_app())).await;
        let (import_app, _tag_calls) = import_app_with_tags(Some("Holiday"));
        let (import_base, _import_server) =
            spawn_test_server(Router::new().nest("/api", import_app)).await;

        let mut job = test_job(
            &format!("{export_base}share/testkey"),
            import_base.as_str(),
            "8a5e1e2b-2222-4444-8888-aaaaaaaaaaaa",
        );
        job.tags = vec!["Family".to_owned(), "Holiday".to_owned()];

        let outcome = run_startup(
            &job,
            Arc::new(ContentHashCache::disabled()),
            Arc::new(Semaphore::new(4)),
            4,
            None,
        )
        .await
        .expect("an unresolved tag must not fail startup");

        // `job.tags` (what was configured) is unaffected — it's `resolve_tags`'s returned
        // ids, threaded into the `SyncContext` this test can't see from here, that quietly
        // drop "Holiday". `run_once`-level coverage of that lives in `sync.rs`.
        assert_eq!(
            outcome.summary.tags,
            vec!["Family".to_owned(), "Holiday".to_owned()]
        );
    }

    #[tokio::test]
    async fn run_startup_fails_when_tags_are_configured_without_tag_permissions() {
        let (export_base, _export_server) =
            spawn_test_server(Router::new().nest("/api", export_app())).await;
        let (import_base, _import_server) =
            spawn_test_server(Router::new().nest("/api", import_app())).await;

        let mut job = test_job(
            &format!("{export_base}share/testkey"),
            import_base.as_str(),
            "8a5e1e2b-2222-4444-8888-aaaaaaaaaaaa",
        );
        job.tags = vec!["Family".to_owned()];

        assert!(
            run_startup(
                &job,
                Arc::new(ContentHashCache::disabled()),
                Arc::new(Semaphore::new(4)),
                4,
                None,
            )
            .await
            .is_err(),
            "the key only has the base REQUIRED_PERMISSIONS, not tag.create/tag.asset"
        );
    }

    #[tokio::test]
    async fn run_startup_happy_path_builds_a_ready_sync_context() {
        let (export_base, _export_server) =
            spawn_test_server(Router::new().nest("/api", export_app())).await;
        let (import_base, _import_server) =
            spawn_test_server(Router::new().nest("/api", import_app())).await;

        let target_album_id = "8a5e1e2b-2222-4444-8888-aaaaaaaaaaaa";
        let job = test_job(
            &format!("{export_base}share/testkey"),
            import_base.as_str(),
            target_album_id,
        );

        let outcome = run_startup(
            &job,
            Arc::new(ContentHashCache::disabled()),
            Arc::new(Semaphore::new(4)),
            4,
            None,
        )
        .await
        .expect("startup should succeed");

        assert_eq!(outcome.summary.export_version, Some(version(3, 1, 0)));
        assert_eq!(outcome.summary.import_version, version(3, 1, 0));
        assert_eq!(
            outcome.summary.source_album_name.as_deref(),
            Some("Holiday 2026")
        );
        assert_eq!(outcome.summary.source_asset_count, 5);
        assert_eq!(outcome.summary.target_album_name, "My Family Photos");
        assert_eq!(outcome.summary.target_album_id.to_string(), target_album_id);
    }

    #[tokio::test]
    async fn run_startup_fails_on_missing_permissions() {
        let (export_base, _export_server) =
            spawn_test_server(Router::new().nest("/api", export_app())).await;
        let restricted_import_app = Router::new()
            .route(
                "/server/version",
                get(|| async {
                    Json(json!({"major": 3, "minor": 1, "patch": 0, "prerelease": null}))
                }),
            )
            .route(
                "/api-keys/me",
                get(|| async {
                    Json(json!({
                        "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6",
                        "name": "read-only-key",
                        "permissions": [dto::PERMISSION_ASSET_UPLOAD],
                        "createdAt": "2024-01-01T00:00:00.000Z",
                        "updatedAt": "2024-01-01T00:00:00.000Z"
                    }))
                }),
            );
        let (import_base, _import_server) =
            spawn_test_server(Router::new().nest("/api", restricted_import_app)).await;

        let job = test_job(
            &format!("{export_base}share/testkey"),
            import_base.as_str(),
            "8a5e1e2b-2222-4444-8888-aaaaaaaaaaaa",
        );

        assert!(
            run_startup(
                &job,
                Arc::new(ContentHashCache::disabled()),
                Arc::new(Semaphore::new(4)),
                4,
                None,
            )
            .await
            .is_err(),
            "startup should have failed: the key only has asset.upload"
        );
    }
}
