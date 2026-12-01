use anyhow::{bail, Context, Result};
use serde_json::Value;

pub struct Job {
    pub entity_id: String,
    pub content_server_url: Option<String>,
    pub force: bool,
    /// `false` writes no satellite rebuild record for this job, in either lane. Absent, null
    /// or non-boolean means `true`.
    pub satellite: bool,
    /// SQS `ApproximateReceiveCount`; 1 for direct/HTTP invokes. Approximate
    /// overcounts but never undercounts, so `>=` last-attempt checks are safe.
    pub receive_count: u32,
}

pub struct Record {
    /// `None` when the record carries no usable `messageId`; such a record can
    /// never be named in a `batchItemFailures` entry.
    pub message_id: Option<String>,
    pub job: Result<Job>,
}

pub enum Event {
    /// Direct invoke (console, `--once`, manual payload): no partial-batch protocol.
    Direct(Job),
    Sqs(Vec<Record>),
}

pub fn parse_event(event: &Value) -> Result<Event> {
    if let Some(records) = event.get("Records").and_then(Value::as_array) {
        let parsed = records
            .iter()
            .enumerate()
            .map(|(i, record)| Record {
                message_id: record
                    .get("messageId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string),
                job: job_from_record(record).with_context(|| format!("SQS record {i}")),
            })
            .collect();
        return Ok(Event::Sqs(parsed));
    }
    Ok(Event::Direct(job_from_value(event)?))
}

fn job_from_record(record: &Value) -> Result<Job> {
    let body = record
        .get("body")
        .and_then(Value::as_str)
        .context("no string body")?;
    let parsed: Value = serde_json::from_str(body).context("body is not JSON")?;
    let mut job = job_from_value(&parsed)?;
    job.receive_count = record
        .pointer("/attributes/ApproximateReceiveCount")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    Ok(job)
}

fn job_from_value(v: &Value) -> Result<Job> {
    let force = v.get("force").and_then(Value::as_bool).unwrap_or(false);
    let satellite = v.get("satellite").and_then(Value::as_bool).unwrap_or(true);

    if let Some(id) = v.get("entityId").and_then(Value::as_str) {
        return Ok(Job {
            entity_id: validated_entity_id(id)?,
            content_server_url: v
                .get("contentServerUrl")
                .and_then(Value::as_str)
                .map(normalize_content_server),
            force,
            satellite,
            receive_count: 1,
        });
    }
    if let Some(id) = v.pointer("/entity/entityId").and_then(Value::as_str) {
        let content_server_url = v
            .get("contentServerUrls")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(normalize_content_server);
        if content_server_url.is_none() {
            bail!("deployment for {id} has no contentServerUrls — not a conversion job");
        }
        return Ok(Job {
            entity_id: validated_entity_id(id)?,
            content_server_url,
            force,
            satellite,
            receive_count: 1,
        });
    }
    bail!("unrecognized event shape: expected entityId or entity.entityId")
}

fn validated_entity_id(id: &str) -> Result<String> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!(
            "invalid entityId {:?}",
            id.chars().take(80).collect::<String>()
        );
    }
    Ok(id.to_string())
}

/// Scheme/shape validation (https, no userinfo, non-empty host) runs
/// unconditionally — an event-supplied URL is attacker-adjacent input and must
/// never point the handler at plaintext or internal targets, allowlist or not.
/// The host allowlist additionally applies when configured.
pub fn validate_content_server(url: &str, allowed: Option<&[String]>) -> Result<()> {
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("content server {url:?} rejected: https required");
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let host = authority.split(':').next().unwrap_or("");
    if authority.contains('@') || host.is_empty() {
        bail!("content server {url:?} rejected: bad authority");
    }
    if !is_public_dns_name(host) {
        bail!(
            "content server {url:?} rejected: host must be a public DNS name, not an IP \
             literal or a local name"
        );
    }
    if let Some(allowed) = allowed {
        if !allowed.iter().any(|a| a == host) {
            bail!("content server host {host:?} is not in ALLOWED_CONTENT_SERVER_HOSTS");
        }
    }
    Ok(())
}

/// A dotted DNS name whose last label starts with a letter: rules out IP literals in any
/// notation (`10.0.0.1`, `0x7f000001`, `[::1]`, a bare integer) and single-label or
/// `localhost`/`localdomain` names that resolve inside the host or network
/// (`localhost.localdomain` is loopback in Amazon Linux's `/etc/hosts`). The allowlist is
/// the real control; this only refuses what can never be a content server.
fn is_public_dns_name(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && labels.last().is_some_and(|tld| {
            tld.as_bytes()[0].is_ascii_alphabetic()
                && !tld.eq_ignore_ascii_case("localhost")
                && !tld.eq_ignore_ascii_case("localdomain")
        })
}

fn normalize_content_server(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    trimmed
        .strip_suffix("/contents")
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jobs_from_event(event: &Value) -> Result<Vec<Job>> {
        match parse_event(event)? {
            Event::Direct(job) => Ok(vec![job]),
            Event::Sqs(records) => records.into_iter().map(|r| r.job).collect(),
        }
    }

    fn records(event: &Value) -> Vec<Record> {
        match parse_event(event).unwrap() {
            Event::Sqs(records) => records,
            Event::Direct(_) => panic!("expected an SQS batch"),
        }
    }

    #[test]
    fn parses_manual_payload() {
        let e = serde_json::json!({"entityId": "bafkabc123", "contentServerUrl": "https://peer.decentraland.org/content/contents/"});
        let jobs = jobs_from_event(&e).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].entity_id, "bafkabc123");
        assert_eq!(
            jobs[0].content_server_url.as_deref(),
            Some("https://peer.decentraland.org/content")
        );
    }

    #[test]
    fn parses_sqs_wrapped_deployment() {
        let body = serde_json::json!({
            "entity": {"entityId": "bafkdef456", "authChain": []},
            "contentServerUrls": ["https://peer.decentraland.org/content"]
        })
        .to_string();
        let e = serde_json::json!({"Records": [{"body": body}]});
        let jobs = jobs_from_event(&e).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].entity_id, "bafkdef456");
    }

    #[test]
    fn keeps_per_record_message_ids_and_isolates_parse_errors() {
        let ok = serde_json::json!({"entityId": "bafkok0001"}).to_string();
        let e = serde_json::json!({"Records": [
            {"messageId": "m-1", "body": ok},
            {"messageId": "m-2", "body": "not json"},
            {"messageId": "", "body": "{}"},
            {"body": "{}"},
        ]});
        let records = records(&e);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].message_id.as_deref(), Some("m-1"));
        assert_eq!(records[0].job.as_ref().unwrap().entity_id, "bafkok0001");
        assert_eq!(records[1].message_id.as_deref(), Some("m-2"));
        assert!(records[1].job.is_err());
        assert!(records[2].message_id.is_none());
        assert!(records[3].message_id.is_none());
    }

    #[test]
    fn parses_receive_count_from_sqs_attributes() {
        let body = serde_json::json!({"entityId": "bafkrc0001"}).to_string();
        let e = serde_json::json!({"Records": [
            {"body": body.clone(), "attributes": {"ApproximateReceiveCount": "3"}},
            {"body": body.clone(), "attributes": {"ApproximateReceiveCount": "junk"}},
            {"body": body},
        ]});
        let jobs = jobs_from_event(&e).unwrap();
        assert_eq!(jobs[0].receive_count, 3);
        assert_eq!(jobs[1].receive_count, 1);
        assert_eq!(jobs[2].receive_count, 1);

        let direct = serde_json::json!({"entityId": "bafkrc0002"});
        assert_eq!(jobs_from_event(&direct).unwrap()[0].receive_count, 1);
    }

    #[test]
    fn parses_force_flag() {
        let e = serde_json::json!({"entityId": "bafkforce1", "force": true});
        assert!(jobs_from_event(&e).unwrap()[0].force);
        let e = serde_json::json!({"entityId": "bafkforce2"});
        assert!(!jobs_from_event(&e).unwrap()[0].force);
    }

    #[test]
    fn parses_satellite_flag() {
        let satellite = |e: Value| jobs_from_event(&e).unwrap()[0].satellite;
        // Absent, null and non-boolean values all mean true, as `force` reads a non-boolean as false.
        assert!(satellite(serde_json::json!({"entityId": "bafksat001"})));
        assert!(satellite(serde_json::json!({"entityId": "bafksat001", "satellite": null})));
        assert!(satellite(serde_json::json!({"entityId": "bafksat001", "satellite": "false"})));
        assert!(satellite(serde_json::json!({"entityId": "bafksat001", "satellite": true})));
        assert!(!satellite(serde_json::json!({"entityId": "bafksat001", "satellite": false})));

        let deployment = |flag: Option<bool>| {
            let mut v = serde_json::json!({
                "entity": {"entityId": "bafksat002"},
                "contentServerUrls": ["https://example.test/content"]
            });
            if let Some(flag) = flag {
                v["satellite"] = serde_json::json!(flag);
            }
            v
        };
        assert!(satellite(deployment(None)));
        assert!(satellite(deployment(Some(true))));
        assert!(!satellite(deployment(Some(false))));
    }

    #[test]
    fn parses_satellite_flag_inside_an_sqs_record() {
        let body = |flag: bool| {
            serde_json::json!({"entityId": "bafksat003", "satellite": flag}).to_string()
        };
        let plain = serde_json::json!({"entityId": "bafksat004"}).to_string();
        let e = serde_json::json!({"Records": [
            {"body": body(false)},
            {"body": body(true)},
            {"body": plain},
        ]});
        let jobs = jobs_from_event(&e).unwrap();
        assert!(!jobs[0].satellite);
        assert!(jobs[1].satellite);
        assert!(jobs[2].satellite);
    }

    #[test]
    fn a_deployment_without_content_server_urls_is_not_a_job() {
        // The legacy LOD-generator messages carried a `lods` array and no content server;
        // that producer is gone, and nothing else is allowed to omit the server.
        let e = serde_json::json!({
            "entity": {"entityId": "bafklod789"},
            "lods": ["https://x/lod0.glb"]
        });
        assert!(jobs_from_event(&e).is_err());
    }

    #[test]
    fn rejects_bad_entity_ids() {
        let e = serde_json::json!({"entityId": "../../etc/passwd"});
        assert!(jobs_from_event(&e).is_err());
        let e = serde_json::json!({"entityId": ""});
        assert!(jobs_from_event(&e).is_err());
    }

    #[test]
    fn rejects_deployment_without_content_server() {
        let e = serde_json::json!({"entity": {"entityId": "bafknourl"}});
        assert!(jobs_from_event(&e).is_err());
    }

    #[test]
    fn content_server_allowlist() {
        let allowed = vec!["peer.decentraland.org".to_string()];
        let ok = |u: &str| validate_content_server(u, Some(&allowed)).is_ok();
        assert!(ok("https://peer.decentraland.org/content"));
        assert!(ok("https://PEER.decentraland.org"));
        assert!(ok("https://peer.decentraland.org:443/content"));
        assert!(!ok("http://peer.decentraland.org/content"));
        assert!(!ok("https://evil.example.com/content"));
        assert!(!ok("https://peer.decentraland.org.evil.com/content"));
        assert!(!ok("https://peer.decentraland.org@evil.com/content"));
        assert!(!ok("https://sub.peer.decentraland.org/content"));
    }

    #[test]
    fn content_server_shape_checks_apply_without_an_allowlist() {
        let ok = |u: &str| validate_content_server(u, None).is_ok();
        // No allowlist: any https host passes (documented fail-open)…
        assert!(ok("https://peer.decentraland.org/content"));
        assert!(ok("https://anything.example.com"));
        // …but scheme/shape validation still applies unconditionally.
        assert!(!ok("http://10.0.3.7:8500"));
        assert!(!ok("http://169.254.169.254/latest/meta-data"));
        assert!(!ok("https://user:pass@evil.example.com/content"));
        assert!(!ok("https://"));
        assert!(!ok("ftp://host"));
        // IP literals in any notation, and local names, even over https.
        for bad in [
            "https://10.0.3.7/content",
            "https://169.254.169.254",
            "https://[::1]/content",
            "https://[fd00::1]:443",
            "https://0x7f000001",
            "https://2130706433",
            "https://127.1",
            "https://localhost/content",
            "https://api.localhost",
            "https://localhost.localdomain",
            "https://peer.LOCALDOMAIN",
            "https://metadata",
            "https://peer..decentraland.org",
            "https://peer_x.decentraland.org",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(ok("https://peer.decentraland.org./content"));
        assert!(ok("https://worlds-content-server.decentraland.org"));
    }
}
