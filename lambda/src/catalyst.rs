use anyhow::{bail, Result};
use std::time::Duration;

const RETRIES: usize = 3;

pub fn agent() -> ureq::Agent {
    let per_host = abgen::clihelp::default_network_concurrency();
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .max_redirects(0)
        .max_idle_connections_per_host(per_host)
        .max_idle_connections(2 * per_host)
        .max_idle_age(Duration::from_secs(60))
        .build()
        .into()
}

pub fn get_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut last: Option<String> = None;
    for attempt in 0..RETRIES {
        match agent.get(url).call() {
            Ok(resp) => {
                let mut buf = Vec::new();
                use std::io::Read;
                resp.into_body().into_reader().read_to_end(&mut buf)?;
                return Ok(buf);
            }
            Err(ureq::Error::StatusCode(code)) => {
                if code == 404 {
                    bail!("404 {url}");
                }
                last = Some(format!("HTTP {code}"));
            }
            Err(e) => last = Some(e.to_string()),
        }
        std::thread::sleep(Duration::from_millis(300 * (attempt as u64 + 1)));
    }
    bail!("GET {url} failed: {}", last.unwrap_or_default())
}

/// `{content_server}/contents/{cid}`.
pub fn content_url(content_server: &str, cid: &str) -> String {
    format!("{}/contents/{cid}", content_server.trim_end_matches('/'))
}

/// Content fetched by `cid`: the bytes are the content that CID names, or an error naming the
/// CID and the host. Every fetch of content by CID in this crate goes through here.
pub fn get_content(agent: &ureq::Agent, content_server: &str, cid: &str) -> Result<Vec<u8>> {
    let url = content_url(content_server, cid);
    let bytes = get_bytes(agent, &url)?;
    abgen::content_hash::ensure_matches(&bytes, cid, &url)?;
    Ok(bytes)
}

/// The entity file served for `entity_id`. The id is the CID of that file, so the document is
/// verified against it, and what a conversion takes from it (content mapping, metadata) is the
/// deployed entity's.
pub fn fetch_entity(
    agent: &ureq::Agent,
    content_server: &str,
    entity_id: &str,
) -> Result<serde_json::Value> {
    let bytes = get_content(agent, content_server, entity_id)?;
    let mut entity: serde_json::Value = serde_json::from_slice(&bytes)?;
    // The verified id is the entity's, whatever `id` the file carries.
    if let Some(object) = entity.as_object_mut() {
        object.insert("id".to_string(), entity_id.into());
    }
    Ok(entity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A loopback content server that answers every request with `body`.
    fn serve(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/content", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    head.push(byte[0]);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        base
    }

    #[test]
    fn content_is_returned_only_when_it_is_the_cid_it_was_asked_for() {
        let cid = abgen::content_hash::hash_v1(b"scene source");
        let agent = agent();
        let good = serve(b"scene source".to_vec());
        assert_eq!(get_content(&agent, &good, &cid).unwrap(), b"scene source");

        let bad = serve(b"other bytes".to_vec());
        let err = format!("{:#}", get_content(&agent, &bad, &cid).unwrap_err());
        assert!(
            err.contains(&cid) && err.contains("does not match"),
            "{err}"
        );
        assert!(err.contains("127.0.0.1"), "{err}");
    }

    #[test]
    fn an_entity_file_that_is_not_its_id_fails_the_conversion() {
        let doc = br#"{"type":"scene","pointers":["0,0"],"content":[]}"#;
        let id = abgen::content_hash::hash_v1(doc);
        let agent = agent();
        let entity = fetch_entity(&agent, &serve(doc.to_vec()), &id).unwrap();
        assert_eq!(entity["type"], "scene");

        let other = br#"{"id":"bafkreib","type":"scene"}"#;
        let other_id = abgen::content_hash::hash_v1(other);
        let entity = fetch_entity(&agent, &serve(other.to_vec()), &other_id).unwrap();
        assert_eq!(entity["id"], other_id.as_str());

        let forged = br#"{"type":"scene","pointers":["0,0"],"content":[{"file":"a","hash":"x"}]}"#;
        let err = fetch_entity(&agent, &serve(forged.to_vec()), &id)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not match"), "{err}");
    }
}
