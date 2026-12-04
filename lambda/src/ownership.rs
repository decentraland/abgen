//! Refuses to convert an entity that another content server holds.
//!
//! Outputs are keyed by content ids and shared between callers, so a deployment that must leave
//! some content servers' entities to their own pipelines names them in
//! `ABGEN_OWNER_CONTENT_SERVERS`. An entity id is a content hash: asking a server for
//! `/contents/{id}` with `HEAD` answers 200 when it holds that entity file and 404 when it does
//! not. When the answer cannot be had, the job is refused rather than guessed.

use anyhow::Result;
use std::time::Duration;

const RETRIES: usize = 3;
/// Per request. The answer is a status line, so a server that has not given one by then is
/// treated as unable to tell rather than waited on for the conversion client's full timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// No redirects: an owner server answers for itself or the check cannot tell.
pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .max_redirects(0)
        .build()
        .into()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ownership {
    /// No configured server holds the entity.
    Unknown,
    /// This configured server holds the entity.
    Owned { server: String },
}

/// The check could not tell. Typed so the job runner can refuse without publishing a failure
/// tombstone: a tombstone is a claim about the entity's conversion, which was never attempted.
#[derive(Debug)]
pub struct CheckFailed(String);

impl std::fmt::Display for CheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckFailed {}

enum Probe {
    Present,
    Absent,
}

/// Asks each server in turn whether it holds `entity_id`. The first that does owns it; an
/// answer other than 200 or 404 from any server tried before that is an error.
pub fn check(agent: &ureq::Agent, servers: &[String], entity_id: &str) -> Result<Ownership> {
    if entity_id.is_empty() || !entity_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(CheckFailed(format!("entity id {entity_id:?} is not alphanumeric")).into());
    }
    for server in servers {
        let url = format!("{}/contents/{entity_id}", server.trim_end_matches('/'));
        match probe(agent, &url).map_err(CheckFailed)? {
            Probe::Present => {
                return Ok(Ownership::Owned {
                    server: server.clone(),
                })
            }
            Probe::Absent => {}
        }
    }
    Ok(Ownership::Unknown)
}

fn probe(agent: &ureq::Agent, url: &str) -> Result<Probe, String> {
    let mut last = String::new();
    for attempt in 0..RETRIES {
        match agent.head(url).call() {
            Ok(resp) => match resp.status().as_u16() {
                200 => return Ok(Probe::Present),
                404 => return Ok(Probe::Absent),
                code if is_transient(code) => last = format!("HEAD {url}: HTTP {code}"),
                code => return Err(format!("HEAD {url}: HTTP {code}")),
            },
            Err(ureq::Error::StatusCode(404)) => return Ok(Probe::Absent),
            Err(ureq::Error::StatusCode(code)) if !is_transient(code) => {
                return Err(format!("HEAD {url}: HTTP {code}"));
            }
            Err(ureq::Error::StatusCode(code)) => last = format!("HEAD {url}: HTTP {code}"),
            Err(e) => last = format!("HEAD {url}: {e}"),
        }
        if attempt + 1 < RETRIES {
            std::thread::sleep(Duration::from_millis(300 * (attempt as u64 + 1)));
        }
    }
    Err(last)
}

fn is_transient(code: u16) -> bool {
    code == 429 || code >= 500
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A loopback content server answering every request with `status`.
    fn serve(status: u16) -> String {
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
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        base
    }

    const ID: &str = "bafkreiexample";

    #[test]
    fn a_server_that_holds_the_entity_owns_it() {
        let agent = agent();
        let servers = vec![serve(404), serve(200)];
        assert_eq!(
            check(&agent, &servers, ID).unwrap(),
            Ownership::Owned {
                server: servers[1].clone()
            }
        );
    }

    #[test]
    fn an_entity_no_server_holds_is_unknown() {
        let agent = agent();
        let servers = vec![serve(404), serve(404)];
        assert_eq!(check(&agent, &servers, ID).unwrap(), Ownership::Unknown);
    }

    #[test]
    fn an_unexpected_answer_is_an_error_the_runner_can_recognise() {
        let agent = agent();
        for status in [500, 403, 302] {
            let err = check(&agent, &[serve(status)], ID).unwrap_err();
            assert!(err.downcast_ref::<CheckFailed>().is_some(), "{status}");
            if status != 302 {
                assert!(format!("{err:#}").contains(&status.to_string()), "{err:#}");
            }
        }
    }

    #[test]
    fn an_entity_id_that_is_not_alphanumeric_is_refused() {
        let agent = agent();
        for id in ["", "a/b", "a?b", "a b", "..", "a#b"] {
            let err = check(&agent, &[serve(200)], id).unwrap_err();
            assert!(err.downcast_ref::<CheckFailed>().is_some(), "{id:?}");
        }
    }
}
