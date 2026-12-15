use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use moka::{future::Cache, Expiry};
use serde::Deserialize;
use serde_json::{json, Map};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::handlers::AbRecordJson;
use super::index::record_for_versions;
use crate::resolver::PLATFORMS;

const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const SMALL_TIMEOUT: Duration = Duration::from_secs(10);
const BULK_TIMEOUT: Duration = Duration::from_secs(20);
const PUBLISHED_PLATFORMS: [&str; 2] = ["windows", "mac"];
const SMALL_BATCH_ENTITIES: usize = 4;
const SMALL_LOOKUPS: usize = 4;
const BULK_LOOKUPS: usize = 32;

type ManifestKey = (String, &'static str);

#[derive(Clone)]
pub(super) struct PublishedRegistry {
    base: String,
    agent: ureq::Agent,
    small_slots: Arc<Semaphore>,
    bulk_slots: Arc<Semaphore>,
    cache: Cache<ManifestKey, ManifestLookup>,
}

#[derive(Clone)]
struct PublishedVersion {
    version: String,
    build_date: String,
}

#[derive(Clone)]
enum ManifestLookup {
    Available(PublishedVersion),
    Missing,
    Unavailable,
}

struct ManifestExpiry;

impl Expiry<ManifestKey, ManifestLookup> for ManifestExpiry {
    fn expire_after_create(
        &self,
        _key: &ManifestKey,
        value: &ManifestLookup,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(match value {
            ManifestLookup::Available(_) => Duration::from_secs(15 * 60),
            ManifestLookup::Missing => Duration::from_secs(120),
            ManifestLookup::Unavailable => Duration::from_secs(3),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    exit_code: i32,
    version: Option<String>,
    date: Option<String>,
    files: Option<Vec<String>>,
}

impl PublishedRegistry {
    pub(super) fn new(base: &str) -> Result<Self> {
        let uri: ureq::http::Uri = base.parse().context("invalid manifest CDN base URL")?;
        ensure!(
            matches!(uri.scheme_str(), Some("https" | "http"))
                && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                && uri.query().is_none(),
            "ABGEN_UPSTREAM_AB_CDN must be an HTTP(S) base URL without credentials or a query"
        );
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(FETCH_TIMEOUT))
                .max_redirects(0)
                .build()
                .into(),
            small_slots: Arc::new(Semaphore::new(SMALL_LOOKUPS)),
            bulk_slots: Arc::new(Semaphore::new(BULK_LOOKUPS)),
            cache: Cache::builder()
                .max_capacity(100_000)
                .expire_after(ManifestExpiry)
                .build(),
        })
    }

    pub(super) async fn records<'a>(
        &self,
        entities: impl Iterator<Item = &'a str>,
        deadline: tokio::time::Instant,
    ) -> Result<HashMap<String, AbRecordJson>> {
        let entities: HashSet<_> = entities
            .filter(|id| !id.is_empty() && id.bytes().all(|ch| ch.is_ascii_alphanumeric()))
            .collect();
        let (slots, parallelism, budget) = if entities.len() <= SMALL_BATCH_ENTITIES {
            (&self.small_slots, SMALL_LOOKUPS, SMALL_TIMEOUT)
        } else {
            (&self.bulk_slots, BULK_LOOKUPS, BULK_TIMEOUT)
        };
        let mut keys = entities
            .into_iter()
            .flat_map(|id| PUBLISHED_PLATFORMS.map(|platform| (id, platform)));
        let mut lookups = JoinSet::new();
        let mut versions = HashMap::<String, Map<String, serde_json::Value>>::new();
        let mut unavailable = false;
        let deadline = deadline.min(tokio::time::Instant::now() + budget);
        tokio::time::timeout_at(deadline, async {
            loop {
                for (id, platform) in keys.by_ref().take(parallelism - lookups.len()) {
                    let key = (id.to_owned(), platform);
                    let registry = self.clone();
                    let slots = slots.clone();
                    lookups.spawn(async move {
                        let result = registry.lookup(&key, slots).await;
                        (key, result)
                    });
                }
                let Some(record) = lookups.join_next().await else {
                    break;
                };
                let ((id, platform), lookup) = record?;
                match lookup {
                    ManifestLookup::Available(bundle) => {
                        versions.entry(id).or_default().insert(
                            platform.to_string(),
                            json!({ "version": bundle.version, "buildDate": bundle.build_date }),
                        );
                    }
                    ManifestLookup::Missing => {}
                    ManifestLookup::Unavailable => unavailable = true,
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("published manifest lookup timed out")??;
        // A broken platform must not hide a different scene or platform that
        // was read successfully. An empty answer after a failed read is
        // retryable, while ordinary missing conversions remain a local miss.
        ensure!(
            !versions.is_empty() || !unavailable,
            "published manifests unavailable and no versions could be read"
        );

        Ok(versions
            .into_iter()
            .filter_map(|(id, mut assets)| {
                for &(_, platform) in PLATFORMS {
                    assets
                        .entry(platform)
                        .or_insert_with(|| json!({ "version": "", "buildDate": "" }));
                }
                record_for_versions(json!({ "assets": assets }))
                    .map(|(v, b, s)| (id, (v, b, json!(s))))
            })
            .collect())
    }

    async fn lookup(&self, key: &ManifestKey, slots: Arc<Semaphore>) -> ManifestLookup {
        self.cache
            .get_with_by_ref(key, async {
                let (id, platform) = key;
                let url = format!("{}/manifest/{id}_{platform}.json", self.base);
                let result = async {
                    // Only the shared cache load consumes a lane permit.
                    let slot = slots.acquire_owned().await?;
                    let agent = self.agent.clone();
                    let fetch_url = url.clone();
                    tokio::task::spawn_blocking(move || {
                        let _slot = slot;
                        fetch_manifest(&agent, &fetch_url)
                    })
                    .await?
                }
                .await;
                match result {
                    Ok(Some(version)) => ManifestLookup::Available(version),
                    Ok(None) => ManifestLookup::Missing,
                    Err(error) => {
                        tracing::warn!(%id, %platform, error = %format!("{error:#}"), "published manifest unavailable");
                        ManifestLookup::Unavailable
                    }
                }
            })
            .await
    }
}

fn fetch_manifest(agent: &ureq::Agent, url: &str) -> Result<Option<PublishedVersion>> {
    let response = match agent
        .get(url)
        .header("User-Agent", crate::catalyst::UA)
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        response.status() == 200,
        "unexpected HTTP {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_MANIFEST_BYTES,
        "manifest exceeds size limit"
    );
    parse_manifest(&bytes)
}

fn parse_manifest(bytes: &[u8]) -> Result<Option<PublishedVersion>> {
    let manifest: Manifest =
        serde_json::from_slice(bytes).context("invalid bundle manifest JSON")?;
    if !matches!(
        manifest.exit_code,
        0 | crate::manifest::EXIT_CONVERSION_ERRORS_TOLERATED
    ) {
        return Ok(None);
    }
    let version = manifest
        .version
        .filter(|value| {
            value.strip_prefix('v').is_some_and(|lane| {
                lane.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && lane
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
            })
        })
        .context("invalid bundle manifest version")?;
    let files = manifest.files.context("bundle manifest has no file list")?;
    ensure!(
        files.iter().all(|file| {
            !file.is_empty()
                && !file.starts_with('.')
                && !file
                    .chars()
                    .any(|ch| matches!(ch, '/' | '\\' | '?' | '#' | '%') || ch.is_control())
        }),
        "bundle manifest contains an invalid file name"
    );
    if !files.iter().any(|file| file != "dcl") {
        return Ok(None);
    }
    let build_date = manifest
        .date
        .filter(|date| chrono::DateTime::parse_from_rfc3339(date).is_ok())
        .unwrap_or_default();
    Ok(Some(PublishedVersion {
        version,
        build_date,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn small_batches_can_load_manifests_while_the_bulk_lane_is_full() {
        let (host, _) = crate::live::stub::serve(vec![(
            "/manifest/scene1_mac.json".into(),
            200,
            br#"{"exitCode":0,"version":"v1002","files":["a_mac"]}"#.to_vec(),
        )]);
        let registry = PublishedRegistry::new(&format!("http://{host}")).unwrap();
        let _bulk = registry
            .bulk_slots
            .acquire_many(BULK_LOOKUPS as u32)
            .await
            .unwrap();
        let records = tokio::time::timeout(
            Duration::from_secs(3),
            registry.records(
                std::iter::once("scene1"),
                tokio::time::Instant::now() + SMALL_TIMEOUT,
            ),
        )
        .await
        .expect("small lookups retain their own slots")
        .unwrap();
        assert_eq!(records["scene1"].0["assets"]["mac"]["version"], "v1002");
    }

    #[tokio::test]
    async fn a_broken_manifest_leaves_healthy_versions_and_has_a_short_negative_cache() {
        let (host, requests) = crate::live::stub::serve(vec![
            (
                "/manifest/scene1_mac.json".into(),
                200,
                b"invalid JSON".to_vec(),
            ),
            ("/manifest/scene1_windows.json".into(), 503, Vec::new()),
            (
                "/manifest/scene2_mac.json".into(),
                200,
                br#"{"exitCode":0,"version":"v1002","files":["a_mac"]}"#.to_vec(),
            ),
        ]);
        let registry = PublishedRegistry::new(&format!("http://{host}")).unwrap();
        let deadline = tokio::time::Instant::now() + SMALL_TIMEOUT;
        let records = registry
            .records(["scene1", "scene2"].into_iter(), deadline)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records["scene2"].0["assets"]["mac"]["version"], "v1002");
        let count = requests.lock().unwrap().len();
        let error = registry
            .records(std::iter::once("scene1"), deadline)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no versions could be read"));
        assert_eq!(requests.lock().unwrap().len(), count);
    }

    #[tokio::test]
    async fn manifest_lookup_respects_the_remaining_request_budget() {
        let (host, requests) = crate::live::stub::serve(Vec::new());
        let registry = PublishedRegistry::new(&format!("http://{host}")).unwrap();
        let _small = registry
            .small_slots
            .acquire_many(SMALL_LOOKUPS as u32)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        let error = registry
            .records(std::iter::once("scene1"), deadline)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("manifest lookup timed out"));
        assert!(requests.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_cold_ordinary_batch_resolves_at_100ms_per_manifest() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/manifest/{file}",
            axum::routing::get(|| async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                r#"{"exitCode":0,"version":"v1002","files":["bundle"]}"#
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let registry = PublishedRegistry::new(&format!("http://{host}")).unwrap();
        let ids: Vec<_> = (0..2_000).map(|id| format!("scene{id}")).collect();
        let records = registry
            .records(
                ids.iter().map(String::as_str),
                tokio::time::Instant::now() + BULK_TIMEOUT,
            )
            .await
            .unwrap();
        assert_eq!(records.len(), ids.len());
        assert!(records.values().all(|row| {
            PUBLISHED_PLATFORMS
                .iter()
                .all(|platform| row.0["assets"][platform]["version"] == "v1002")
        }));
        assert_eq!(records["scene0"].0["assets"]["webgl"]["version"], "");
        server.abort();
    }

    #[test]
    fn only_valid_published_conversions_supply_a_version() {
        let full = br#"{"exitCode":0,"version":"v1002","date":"2026-12-15T16:01:06Z","files":["a_mac","dcl"]}"#;
        let version = parse_manifest(full).unwrap().unwrap();
        assert_eq!(version.version, "v1002");
        assert_eq!(version.build_date, "2026-12-15T16:01:06Z");
        let partial = br#"{"exitCode":12,"version":"v1003","files":["b_mac"]}"#;
        assert_eq!(parse_manifest(partial).unwrap().unwrap().version, "v1003");
        let wearable = br#"{"exitCode":0,"version":"v49w","files":["wearable_mac"]}"#;
        assert_eq!(parse_manifest(wearable).unwrap().unwrap().version, "v49w");
        for body in [
            br#"{"exitCode":1,"version":"v1002","files":["a_mac"]}"#.as_slice(),
            br#"{"exitCode":0,"version":"v1002","files":["dcl"]}"#,
        ] {
            assert!(parse_manifest(body).unwrap().is_none());
        }
        for body in [
            b"not JSON".as_slice(),
            br#"{"version":"v1002","files":["a_mac"]}"#,
            br#"{"exitCode":0,"version":"../v1002","files":["a_mac"]}"#,
            br#"{"exitCode":0,"version":"v1002","files":["../a_mac"]}"#,
        ] {
            assert!(parse_manifest(body).is_err());
        }
    }
}
