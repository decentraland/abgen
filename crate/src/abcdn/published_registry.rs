use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use moka::future::Cache;
use serde::Deserialize;
use serde_json::{json, Map};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::handlers::AbRecordJson;
use super::index::record_for_versions;
use crate::resolver::PLATFORMS;

const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const BATCH_TIMEOUT: Duration = Duration::from_secs(10);
const SMALL_BATCH_ENTITIES: usize = 4;
const SMALL_LOOKUPS: usize = 4;
const BULK_LOOKUPS: usize = 12;

type ManifestKey = (String, &'static str);

#[derive(Clone)]
pub(super) struct PublishedRegistry {
    base: String,
    agent: ureq::Agent,
    small_slots: Arc<Semaphore>,
    bulk_slots: Arc<Semaphore>,
    cache: Cache<ManifestKey, Option<PublishedVersion>>,
}

#[derive(Clone)]
struct PublishedVersion {
    version: String,
    build_date: String,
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
                .time_to_live(Duration::from_secs(30))
                .build(),
        })
    }

    pub(super) async fn records<'a>(
        &self,
        entities: impl Iterator<Item = &'a str>,
    ) -> Result<HashMap<String, AbRecordJson>> {
        let entities: HashSet<_> = entities
            .filter(|id| !id.is_empty() && id.bytes().all(|ch| ch.is_ascii_alphanumeric()))
            .collect();
        let (slots, parallelism) = if entities.len() <= SMALL_BATCH_ENTITIES {
            (&self.small_slots, SMALL_LOOKUPS)
        } else {
            (&self.bulk_slots, BULK_LOOKUPS)
        };
        let mut keys = entities
            .into_iter()
            .flat_map(|id| (0..PLATFORMS.len()).map(move |index| (id, PLATFORMS[index].1)));
        let mut lookups = JoinSet::new();
        let mut versions = HashMap::<String, Map<String, serde_json::Value>>::new();
        tokio::time::timeout(BATCH_TIMEOUT, async {
            loop {
                for (id, platform) in keys.by_ref().take(parallelism - lookups.len()) {
                    let key = (id.to_owned(), platform);
                    let registry = self.clone();
                    let slots = slots.clone();
                    lookups.spawn(async move {
                        let result = registry.lookup(&key, slots).await?;
                        Ok::<_, anyhow::Error>((key, result))
                    });
                }
                let Some(record) = lookups.join_next().await else {
                    break;
                };
                let ((id, platform), version) = record??;
                if let Some(bundle) = version {
                    versions.entry(id).or_default().insert(
                        platform.to_string(),
                        json!({ "version": bundle.version, "buildDate": bundle.build_date }),
                    );
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("published manifest lookup timed out")??;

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

    async fn lookup(
        &self,
        key: &ManifestKey,
        slots: Arc<Semaphore>,
    ) -> Result<Option<PublishedVersion>> {
        if let Some(cached) = self.cache.get(key).await {
            return Ok(cached);
        }
        // Acquire the lane before starting a shared cache load. A small
        // request for the same key can proceed while a bulk request queues.
        let slot = slots.acquire_owned().await?;
        self.cache
            .try_get_with_by_ref(key, async move {
                let agent = self.agent.clone();
                let (id, platform) = key;
                let url = format!("{}/manifest/{id}_{platform}.json", self.base);
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    fetch_manifest(&agent, &url).with_context(|| format!("GET {url}"))
                })
                .await?
            })
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}"))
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
            registry.records(std::iter::once("scene1")),
        )
        .await
        .expect("small lookups retain their own slots")
        .unwrap();
        assert_eq!(records["scene1"].0["assets"]["mac"]["version"], "v1002");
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
