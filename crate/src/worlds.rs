use crate::local_store::LocalContentStore;
use crate::{anyhow, Context, Result};
use rayon::prelude::*;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};

pub const WORLDS_URL_ENV: &str = "ABGEN_WORLDS_URL";
pub const WORLDS_CONTENT_FALLBACK_ENV: &str = "ABGEN_WORLDS_CONTENT_URL";
pub const DEFAULT_WORLDS_URL: &str = "https://worlds-content-server.decentraland.org";

pub fn parse_content_fallback(raw: Option<&str>) -> Option<String> {
    match raw {
        None => Some(DEFAULT_WORLDS_URL.to_string()),
        Some(v) => {
            let v = v.trim();
            if v.is_empty() || crate::clihelp::bool_token(v) == Some(false) {
                None
            } else {
                Some(v.trim_end_matches('/').to_string())
            }
        }
    }
}

pub fn content_fallback_from_env() -> Option<String> {
    let raw = std::env::var(WORLDS_CONTENT_FALLBACK_ENV).ok();
    parse_content_fallback(raw.as_deref())
}

pub struct WorldScene {
    pub entity_id: String,
    pub base_url: String,
}

pub fn worlds_url_from_env() -> String {
    std::env::var(WORLDS_URL_ENV)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_WORLDS_URL.to_string())
}

pub const SERVE_FETCH_TIMEOUT_SECS: u64 = 20;

const MAX_BODY_BYTES: u64 = 512 * 1024 * 1024;

fn read_capped(reader: &mut impl Read, cap: u64, url: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take(cap + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read body of {url}"))?;
    if buf.len() as u64 > cap {
        return Err(anyhow!(
            "body of {url} exceeds the {cap}-byte cap; refusing to truncate"
        ));
    }
    Ok(buf)
}

fn http_get_timeout(url: &str, timeout_secs: u64) -> Result<Vec<u8>> {
    let resp = ureq::get(url)
        .config()
        .timeout_global(Some(std::time::Duration::from_secs(timeout_secs)))
        .max_redirects(0)
        .build()
        .call()
        .with_context(|| format!("GET {url}"))?;
    read_capped(&mut resp.into_body().into_reader(), MAX_BODY_BYTES, url)
}

fn http_get(url: &str) -> Result<Vec<u8>> {
    http_get_timeout(url, 120)
}

pub fn parse_scene_urn(urn: &str, worlds_url: &str) -> Result<WorldScene> {
    let after = urn
        .strip_prefix("urn:decentraland:entity:")
        .ok_or_else(|| anyhow!("unexpected scene urn '{urn}'"))?;
    let (cid, query) = after.split_once('?').unwrap_or((after, ""));
    if cid.is_empty() {
        return Err(anyhow!("empty entity id in scene urn '{urn}'"));
    }
    let base_url = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("baseUrl="))
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}/contents/", worlds_url.trim_end_matches('/')));
    Ok(WorldScene {
        entity_id: cid.to_string(),
        base_url,
    })
}

pub fn scenes_from_about(about: &serde_json::Value, worlds_url: &str) -> Result<Vec<WorldScene>> {
    let urns = about
        .pointer("/configurations/scenesUrn")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("no configurations.scenesUrn in about payload"))?;
    urns.iter()
        .map(|u| parse_scene_urn(u.as_str().unwrap_or(""), worlds_url))
        .collect()
}

pub fn resolve_world(worlds_url: &str, name: &str) -> Result<Vec<WorldScene>> {
    resolve_world_bounded(worlds_url, name, 120)
}

pub fn resolve_world_bounded(
    worlds_url: &str,
    name: &str,
    timeout_secs: u64,
) -> Result<Vec<WorldScene>> {
    Ok(world_listing(worlds_url, name, timeout_secs)?.scenes)
}

pub(crate) struct WorldListing {
    pub scenes: Vec<WorldScene>,
    #[cfg(feature = "server")]
    pub spawn_override: Option<(i64, i64)>,
}

#[cfg(any(feature = "server", test))]
fn spawn_from_about(about: &serde_json::Value) -> Option<(i64, i64)> {
    let (x, y) = about.get("spawnCoordinates")?.as_str()?.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

pub(crate) fn world_listing(
    worlds_url: &str,
    name: &str,
    timeout_secs: u64,
) -> Result<WorldListing> {
    let about_url = format!("{}/world/{name}/about", worlds_url.trim_end_matches('/'));
    let about: serde_json::Value =
        serde_json::from_slice(&http_get_timeout(&about_url, timeout_secs)?)
            .with_context(|| format!("parse {about_url}"))?;
    Ok(WorldListing {
        scenes: scenes_from_about(&about, worlds_url).with_context(|| about_url)?,
        #[cfg(feature = "server")]
        spawn_override: spawn_from_about(&about),
    })
}

fn ip_is_blocked(ip: &IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || v4.is_link_local() || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

fn guard_base_url(url: &str) -> Result<()> {
    guard_base_url_with(
        url,
        crate::clihelp::env_bool("ABGEN_ALLOW_PRIVATE_BASE_URL", false),
    )
}

fn guard_base_url_with(url: &str, allow_private: bool) -> Result<()> {
    if allow_private {
        return Ok(());
    }
    let lower = url.to_ascii_lowercase();
    let (rest, default_port) = if let Some(rest) = lower.strip_prefix("https://") {
        (rest, 443u16)
    } else if let Some(rest) = lower.strip_prefix("http://") {
        (rest, 80u16)
    } else {
        return Err(anyhow!("refusing base_url {url}: non-http(s) scheme"));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let authority = match authority.rsplit_once('@') {
        Some((_, after)) => after,
        None => authority,
    };
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, tail) = inner
            .split_once(']')
            .ok_or_else(|| anyhow!("refusing base_url {url}: malformed ipv6 authority"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse::<u16>().unwrap_or(default_port),
            None => default_port,
        };
        (h, port)
    } else if let Some((h, p)) = authority.split_once(':') {
        (h, p.parse::<u16>().unwrap_or(default_port))
    } else {
        (authority, default_port)
    };
    let addrs = match (host, port).to_socket_addrs() {
        Ok(addrs) => addrs,
        Err(_) => return Ok(()),
    };
    for addr in addrs {
        let ip = match addr.ip() {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            v4 => v4,
        };
        if ip_is_blocked(&ip) {
            return Err(anyhow!(
                "refusing base_url {url}: resolves to blocked address {ip}"
            ));
        }
    }
    Ok(())
}

/// The entity file of `scene`, fetched by its id and verified against it: the id is the CID of
/// the file's bytes, so a server cannot answer with another document.
pub fn fetch_scene_entity(scene: &WorldScene, timeout_secs: u64) -> Result<serde_json::Value> {
    let url = format!("{}{}", scene.base_url, scene.entity_id);
    guard_base_url(&url)?;
    entity_from_url(&url, &scene.entity_id, timeout_secs)
}

fn entity_from_url(url: &str, entity_id: &str, timeout_secs: u64) -> Result<serde_json::Value> {
    let raw = http_get_timeout(url, timeout_secs)?;
    crate::content_hash::ensure_matches(&raw, entity_id, url)?;
    let mut v: serde_json::Value =
        serde_json::from_slice(&raw).with_context(|| format!("parse entity {url}"))?;
    crate::catalyst::ensure_entity_id(&mut v, entity_id);
    Ok(v)
}

/// Downloads `cid` from `base_url` into `store`: the bytes are written only when they are the
/// content `cid` names, and are returned.
fn download_into_store(store: &LocalContentStore, base_url: &str, cid: &str) -> Result<Vec<u8>> {
    let url = format!("{base_url}{cid}");
    let data = http_get(&url)?;
    crate::content_hash::ensure_matches(&data, cid, &url)?;
    store.write(cid, &data)?;
    Ok(data)
}

/// Fills in `cid` when `store` has no file for it. A file already there is taken as it is:
/// stores are directories that outlive a run, and every writer in this crate verifies, but
/// a file put there by something else is not rechecked here.
fn fetch_to_store(store: &LocalContentStore, base_url: &str, cid: &str) -> Result<bool> {
    if store.exists(cid) {
        return Ok(false);
    }
    download_into_store(store, base_url, cid)?;
    Ok(true)
}

pub fn fetch_scene_into_store(
    store: &LocalContentStore,
    scene: &WorldScene,
) -> Result<(usize, usize)> {
    guard_base_url(&scene.base_url)?;
    fill_store_for_scene(store, scene)
}

fn fill_store_for_scene(store: &LocalContentStore, scene: &WorldScene) -> Result<(usize, usize)> {
    // The entity file decides which content is fetched and converted, so a copy already in the
    // store is used only when it is the file the id names; otherwise it is downloaded again.
    let entity_bytes = match store.fetch(&scene.entity_id) {
        Ok(bytes) if crate::content_hash::verify_hash(&bytes, &scene.entity_id) => bytes,
        _ => download_into_store(store, &scene.base_url, &scene.entity_id)
            .with_context(|| format!("fetch entity {}", scene.entity_id))?,
    };
    let entity: serde_json::Value = serde_json::from_slice(&entity_bytes)
        .with_context(|| format!("parse entity {}", scene.entity_id))?;
    let hashes: Vec<String> = entity
        .get("content")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| Some(c.get("hash")?.as_str()?.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let t0 = std::time::Instant::now();
    let total = hashes.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let downloaded = std::sync::atomic::AtomicUsize::new(0);
    let last_print_ms = std::sync::atomic::AtomicU64::new(0);
    use std::sync::atomic::Ordering;
    let fetched: usize = hashes
        .par_iter()
        .map(|hash| {
            let new = match fetch_to_store(store, &scene.base_url, hash) {
                Ok(new) => usize::from(new),
                Err(e) => {
                    eprintln!("{}: {hash}: {e:#}", scene.entity_id);
                    0
                }
            };
            let d = done.fetch_add(1, Ordering::Relaxed) + 1;
            let dl = downloaded.fetch_add(new, Ordering::Relaxed) + new;
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let last = last_print_ms.load(Ordering::Relaxed);
            if dl > 0
                && elapsed_ms.saturating_sub(last) >= 2000
                && last_print_ms
                    .compare_exchange(last, elapsed_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                eprintln!(
                    "fetch-missing: {}: {d}/{total} content files ({dl} downloaded, {:.0}s)",
                    scene.entity_id,
                    t0.elapsed().as_secs_f64()
                );
            }
            new
        })
        .sum();
    Ok((fetched, hashes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_capped_refuses_truncation() {
        let mut small = std::io::Cursor::new(vec![7u8; 10]);
        let got = read_capped(&mut small, 10, "u").unwrap();
        assert_eq!(got.len(), 10);
        let mut big = std::io::Cursor::new(vec![7u8; 11]);
        let err = read_capped(&mut big, 10, "u").unwrap_err();
        assert!(err.to_string().contains("refusing to truncate"), "{err}");
    }

    #[test]
    fn content_fallback_parsing() {
        assert_eq!(
            parse_content_fallback(None),
            Some(DEFAULT_WORLDS_URL.to_string())
        );
        assert_eq!(parse_content_fallback(Some("")), None);
        assert_eq!(parse_content_fallback(Some("off")), None);
        assert_eq!(parse_content_fallback(Some("0")), None);
        assert_eq!(
            parse_content_fallback(Some("https://w.example/")),
            Some("https://w.example".to_string())
        );
    }

    #[test]
    fn urn_with_base_url_query() {
        let s = parse_scene_urn(
            "urn:decentraland:entity:bafkreiabc?=&baseUrl=https://example.org/contents/",
            DEFAULT_WORLDS_URL,
        )
        .unwrap();
        assert_eq!(s.entity_id, "bafkreiabc");
        assert_eq!(s.base_url, "https://example.org/contents/");
    }

    #[test]
    fn urn_without_query_uses_worlds_url_default() {
        let s = parse_scene_urn("urn:decentraland:entity:bafkreixyz", "https://w.example").unwrap();
        assert_eq!(s.entity_id, "bafkreixyz");
        assert_eq!(s.base_url, "https://w.example/contents/");
    }

    #[test]
    fn non_entity_urn_is_rejected() {
        assert!(parse_scene_urn("urn:decentraland:off-chain:x", DEFAULT_WORLDS_URL).is_err());
    }

    #[test]
    fn guard_base_url_rejects_private_and_honors_escape() {
        for url in [
            "http://127.0.0.1:8000/contents/",
            "http://10.0.0.5/contents/",
            "https://169.254.169.254/contents/",
            "http://100.100.100.100/contents/",
            "http://0.0.0.0/contents/",
            "http://[::1]/contents/",
            "http://[fc00::1]/contents/",
            "http://[fe80::1]/contents/",
            "ftp://1.1.1.1/contents/",
        ] {
            assert!(
                guard_base_url_with(url, false).is_err(),
                "{url} should be refused"
            );
        }
        for url in [
            "http://1.1.1.1/contents/",
            "https://8.8.8.8:443/contents/",
            "http://[2606:4700:4700::1111]/contents/",
        ] {
            assert!(guard_base_url_with(url, false).is_ok(), "{url} should pass");
        }
        assert!(guard_base_url_with("http://127.0.0.1:8000/contents/", true).is_ok());
    }

    #[test]
    fn about_spawn_requires_a_single_signed_pair() {
        use serde_json::json;
        assert_eq!(
            spawn_from_about(&json!({"spawnCoordinates": " -5, 2 "})),
            Some((-5, 2))
        );
        for value in [
            json!(null),
            json!([1, 2]),
            json!("1,2,3"),
            json!("1,y"),
            json!("1"),
        ] {
            assert_eq!(spawn_from_about(&json!({"spawnCoordinates": value})), None);
        }
        assert_eq!(spawn_from_about(&json!({})), None);
    }

    #[test]
    fn about_payload_yields_scenes() {
        let about: serde_json::Value = serde_json::from_str(
            r#"{"configurations":{"scenesUrn":["urn:decentraland:entity:bafkreiabc?=&baseUrl=https://w.example/contents/"]}}"#,
        )
        .unwrap();
        let scenes = scenes_from_about(&about, DEFAULT_WORLDS_URL).unwrap();
        assert_eq!(scenes.len(), 1);
        assert_eq!(scenes[0].entity_id, "bafkreiabc");
    }

    fn temp_store(tag: &str) -> (LocalContentStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "abgen-worlds-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (LocalContentStore::new(&dir), dir)
    }

    fn entity_doc(hashes: &[&str]) -> Vec<u8> {
        let content: Vec<serde_json::Value> = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| serde_json::json!({"file": format!("f{i}.bin"), "hash": h}))
            .collect();
        serde_json::json!({"type": "scene", "pointers": ["0,0"], "content": content})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn scene_entity_file_must_be_the_content_its_id_names() {
        let doc = entity_doc(&[]);
        let id = crate::content_hash::hash_v1(&doc);
        let (host, _) =
            crate::live::stub::serve_verified(vec![(format!("/contents/{id}"), 200, doc.clone())]);
        let url = format!("http://{host}/contents/{id}");
        let entity = entity_from_url(&url, &id, 5).unwrap();
        assert_eq!(entity["id"], id.as_str());
        assert_eq!(entity["type"], "scene");

        let other = br#"{"id":"bafkreib","type":"scene","content":[]}"#.to_vec();
        let other_id = crate::content_hash::hash_v1(&other);
        let (host, _) =
            crate::live::stub::serve_verified(vec![(format!("/contents/{other_id}"), 200, other)]);
        let url = format!("http://{host}/contents/{other_id}");
        let entity = entity_from_url(&url, &other_id, 5).unwrap();
        assert_eq!(entity["id"], other_id.as_str());

        let (host, _) = crate::live::stub::serve_verified(vec![(
            format!("/contents/{id}"),
            200,
            entity_doc(&["bafkreievil"]),
        )]);
        let err = entity_from_url(&format!("http://{host}/contents/{id}"), &id, 5)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&id) && err.contains("does not match"), "{err}");
    }

    #[test]
    fn store_fill_drops_content_that_is_not_its_cid() {
        let good_id = crate::content_hash::hash_v1(b"good-bytes");
        let bad_id = crate::content_hash::hash_v1(b"expected-bytes");
        let doc = entity_doc(&[&good_id, &bad_id]);
        let id = crate::content_hash::hash_v1(&doc);
        let (host, _) = crate::live::stub::serve_verified(vec![
            (format!("/contents/{id}"), 200, doc.clone()),
            (format!("/contents/{good_id}"), 200, b"good-bytes".to_vec()),
            (
                format!("/contents/{bad_id}"),
                200,
                b"planted-bytes".to_vec(),
            ),
        ]);
        let scene = WorldScene {
            entity_id: id.clone(),
            base_url: format!("http://{host}/contents/"),
        };
        let (store, dir) = temp_store("fill");
        let (fetched, total) = fill_store_for_scene(&store, &scene).unwrap();
        assert_eq!((fetched, total), (1, 2));
        assert_eq!(store.fetch(&id).unwrap(), doc);
        assert_eq!(store.fetch(&good_id).unwrap(), b"good-bytes");
        assert!(!store.exists(&bad_id), "mismatching bytes are never stored");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_fill_refuses_an_entity_file_that_is_not_its_id() {
        let doc = entity_doc(&["bafkreigood"]);
        let id = crate::content_hash::hash_v1(&doc);
        let (host, _) = crate::live::stub::serve_verified(vec![(
            format!("/contents/{id}"),
            200,
            entity_doc(&["bafkreievil"]),
        )]);
        let scene = WorldScene {
            entity_id: id.clone(),
            base_url: format!("http://{host}/contents/"),
        };
        let (store, dir) = temp_store("badentity");
        let err = format!("{:#}", fill_store_for_scene(&store, &scene).unwrap_err());
        assert!(err.contains("does not match"), "{err}");
        assert!(!store.exists(&id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_fill_replaces_a_stored_entity_file_that_is_not_its_id() {
        let doc = entity_doc(&[]);
        let id = crate::content_hash::hash_v1(&doc);
        let (host, _) =
            crate::live::stub::serve_verified(vec![(format!("/contents/{id}"), 200, doc.clone())]);
        let scene = WorldScene {
            entity_id: id.clone(),
            base_url: format!("http://{host}/contents/"),
        };
        let (store, dir) = temp_store("staleentity");
        store.write(&id, &entity_doc(&["bafkreievil"])).unwrap();
        assert_eq!(fill_store_for_scene(&store, &scene).unwrap(), (0, 0));
        assert_eq!(store.fetch(&id).unwrap(), doc);
        let _ = std::fs::remove_dir_all(dir);
    }
}
