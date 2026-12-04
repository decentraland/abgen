mod bevy;
mod catalyst;
mod config;
mod convert;
mod emf;
mod event;
mod http;
mod lod;
mod notify;
mod output;
mod ownership;
mod runtime;
mod satellite;

use anyhow::{Context, Result};

fn main() {
    abgen::lodgen::scenerun::run_sandbox_child_if_requested();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("--once") => {
            let Some(path) = argv.get(1) else {
                eprintln!("--once needs an event file path");
                std::process::exit(2);
            };
            if scenerun_mode() {
                init_tracing();
                emf::init();
            } else {
                init();
            }
            let mut cfg = config::Config::from_env();
            if scenerun_mode() {
                init_scenerun(&cfg);
            }
            cfg.keep_output = true;
            let result = run_once(&cfg, path);
            emf::flush();
            match result {
                Ok(v) => {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
                    if v["statusCode"].as_u64().unwrap_or(200) >= 400 {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("error: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        Some("-h") | Some("--help") => {
            eprintln!(
                "usage: abgen-lambda [--once EVENT.json]\n\
                 \n\
                 With no arguments, serves the AWS Lambda runtime API\n\
                 (AWS_LAMBDA_RUNTIME_API must be set — Lambda sets it).\n\
                 --once EVENT.json handles a single event locally and exits.\n\
                 \n\
                 env: PLATFORMS (windows,mac), AB_VERSION (v49), ABGEN_CACHE_DIR,\n\
                 \x20    CONTENT_SERVER_URL, OUT_ROOT, KEEP_OUTPUT,\n\
                 \x20    ABGEN_S3_ENDPOINT, ABGEN_S3_BUCKET, ABGEN_S3_REGION,\n\
                 \x20    ABGEN_S3_PATH_STYLE, ABGEN_S3_READ_ONLY (+ AWS credentials),\n\
                 \x20    ABGEN_SNS_TOPIC_ARN, ABGEN_SNS_ENDPOINT,\n\
                 \x20    ABGEN_REDIS_URL, ABGEN_REDIS_TTL_SECONDS,\n\
                 \x20    ABGEN_HTTP_SECRET (required by the Function URL POST path),\n\
                 \x20    ABGEN_EMF_NAMESPACE (CloudWatch EMF metrics on stdout),\n\
                 \x20    ABGEN_LOG_FORMAT (json for JSON logs), RUST_LOG (filter,\n\
                 \x20    default abgen=info,abgen_lambda=info),\n\
                 \x20    ABGEN_OWNER_CONTENT_SERVERS (comma-separated content server\n\
                 \x20    base URLs whose entities are refused, never converted;\n\
                 \x20    unset: no check),\n\
                 \x20    ABGEN_MAX_RECEIVE_COUNT (default 3 — on the final SQS\n\
                 \x20    receive a failed conversion publishes an exitCode-5\n\
                 \x20    tombstone manifest and acks instead of going to the DLQ),\n\
                 \x20    ENABLE_LODS (off: LOD jobs are acked and skipped; on: LOD_LEVELS\n\
                 \x20    are regenerated from the scene and written to LOD/<level>/ and\n\
                 \x20    lods-unity/manifests/ — the deployment's FBX sources are unused),\n\
                 \x20    LOD_LEVELS (default 1; 0,1 for both levels),\n\
                 \x20    ABGEN_SCENERUN_FUNCTION (run LOD scenes in that function),\n\
                 \x20    ABGEN_SCENERUN_TIMEOUT_S (default 300),\n\
                 \x20    ABGEN_SANDBOX_PARENT_MEMORY (scenerun: refuse | accept),\n\
                 \x20    ABGEN_LAMBDA_MODE (convert | scenerun: only run scenes for\n\
                 \x20    another function's LOD lane)"
            );
        }
        Some(other) => {
            eprintln!("unknown argument: {other} (try --help)");
            std::process::exit(2);
        }
        None if scenerun_mode() => {
            init_tracing();
            emf::init();
            let cfg = config::Config::from_env();
            init_scenerun(&cfg);
            eprintln!("init: scene runner mode ({MODE_ENV}=scenerun)");
            runtime::serve(&cfg, handle_scenerun);
        }
        None => {
            init();
            if std::env::var_os(PARENT_MEMORY_ENV).is_some() {
                eprintln!(
                    "init: {PARENT_MEMORY_ENV} is ignored outside {MODE_ENV}=scenerun; this \
                     function runs no scenes with a dumpable parent"
                );
            }
            let cfg = config::Config::from_env();
            runtime::serve(&cfg, handle);
        }
    }
}

fn init() {
    init_tracing();
    emf::init();
    abgen::builder::require_templates().unwrap_or_else(|e| {
        eprintln!(
            "fatal: build templates unavailable ({}): {e:#}",
            abgen::builder::template_source()
        );
        std::process::exit(1);
    });
    abgen::arm_gpu_default();
    abgen::texencode_cache::enable_with_profile(abgen::texencode_cache::CacheProfile::Lambda);
    abgen::decode_cache::enable();
    if abgen::sns::Sns::global().is_some() {
        eprintln!("init: finished-event publishing enabled (ABGEN_SNS_TOPIC_ARN)");
    }
    if abgen::rediscache::enabled() {
        eprintln!("init: redis hit-cache enabled (ABGEN_REDIS_URL)");
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "abgen=info,abgen_lambda=info".into());
    let json_logs = std::env::var("ABGEN_LOG_FORMAT")
        .map(|v| v.trim().eq_ignore_ascii_case("json"))
        .unwrap_or(false);
    if json_logs {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .init();
    }
}

/// Selects what the function does. Unset: convert (the default). `scenerun`: run one
/// scene per invocation for another function's LOD lane
/// (`abgen::lodgen::scenerun::remote`) and nothing else.
const MODE_ENV: &str = "ABGEN_LAMBDA_MODE";

/// Scene runner start-up: refuses to serve without a content server allowlist, and lets
/// the sandbox run scenes under a parent the runtime will not make non-dumpable. The
/// runner holds nothing a scene could use (its role only writes its own logs). The
/// self-test requires the child to be refused the parent's memory unless
/// `ABGEN_SANDBOX_PARENT_MEMORY=accept`; that is only safe on a function created with tenant
/// isolation, which the converter invokes with one tenant per entity.
fn init_scenerun(cfg: &config::Config) {
    if let Err(e) = scenerun_preflight(cfg) {
        eprintln!("fatal: {e:#}");
        std::process::exit(1);
    }
    abgen::lodgen::scenerun::sandbox::accept_dumpable_parent();
    match parent_memory_policy(std::env::var(PARENT_MEMORY_ENV).ok().as_deref()) {
        Ok(true) => {
            abgen::lodgen::scenerun::sandbox::accept_parent_memory_access();
            eprintln!("init: scenes may run where the child can access this process's memory ({PARENT_MEMORY_ENV}=accept)");
        }
        Ok(false) => {}
        Err(e) => {
            eprintln!("fatal: {e}");
            std::process::exit(1);
        }
    }
}

/// Scene runner only: whether scenes may run when the runtime lets the sandbox child read
/// and write this process's memory (AWS Lambda does). Unset or `refuse`: they may not.
const PARENT_MEMORY_ENV: &str = "ABGEN_SANDBOX_PARENT_MEMORY";

fn parent_memory_policy(value: Option<&str>) -> Result<bool> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("refuse") => Ok(false),
        Some("accept") => Ok(true),
        Some(other) => {
            anyhow::bail!("{PARENT_MEMORY_ENV}={other:?} is neither `refuse` nor `accept`")
        }
    }
}

fn scenerun_preflight(cfg: &config::Config) -> Result<()> {
    match cfg.allowed_content_server_hosts.as_deref() {
        Some(hosts) if !hosts.is_empty() => Ok(()),
        _ => anyhow::bail!(
            "{MODE_ENV}=scenerun needs ALLOWED_CONTENT_SERVER_HOSTS: it fetches whatever \
             content server a request names"
        ),
    }
}

fn scenerun_mode() -> bool {
    match std::env::var(MODE_ENV) {
        Ok(v) if v.trim().eq_ignore_ascii_case("scenerun") => true,
        Ok(v) if v.trim().is_empty() || v.trim().eq_ignore_ascii_case("convert") => false,
        Ok(v) => {
            eprintln!("fatal: {MODE_ENV}={v:?} is neither `convert` nor `scenerun`");
            std::process::exit(1);
        }
        Err(_) => false,
    }
}

/// Scene runner invocations: only scenerun requests, and only for content servers this
/// function would convert from. Anything else is an error, never a conversion.
fn handle_scenerun(cfg: &config::Config, event: &serde_json::Value) -> Result<serde_json::Value> {
    use abgen::lodgen::scenerun::remote;
    if !remote::is_request(event) {
        anyhow::bail!("scene runner mode accepts scenerun requests only");
    }
    remote::serve(
        event,
        &|server: &str| {
            event::validate_content_server(server, cfg.allowed_content_server_hosts.as_deref())
        },
        abgen::lambda_invoke::invocation_remaining(),
    )
}

fn run_once(cfg: &config::Config, path: &str) -> Result<serde_json::Value> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read event file {path}"))?;
    let event: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parse event file {path} as JSON"))?;
    if scenerun_mode() {
        return handle_scenerun(cfg, &event);
    }
    handle(cfg, &event)
}

fn handle(cfg: &config::Config, event: &serde_json::Value) -> Result<serde_json::Value> {
    match http::Request::from_event(event) {
        Some(req) => Ok(handle_http(cfg, &req)),
        None => run_jobs(cfg, event::parse_event(event)?),
    }
}

/// Function URL invocations answer in-band: every outcome, including refusals
/// and handler errors, is an HTTP response rather than a Lambda error.
/// Client mistakes (unrecognized event shape) are `400`; handler errors are a
/// `500` with a generic body — the error chain names internal paths, upstream
/// URLs and ARNs, so it goes to the log only, never over the wire.
fn handle_http(cfg: &config::Config, req: &http::Request) -> serde_json::Value {
    let payload = match http::accept(cfg.http_secret.as_deref(), req) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let parsed = match event::parse_event(&payload) {
        Ok(parsed) => parsed,
        Err(e) => return http::respond(400, serde_json::json!({"error": format!("{e:#}")})),
    };
    match run_jobs(cfg, parsed) {
        Ok(v) => {
            let failed = v
                .get("batchItemFailures")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|a| !a.is_empty());
            http::respond(if failed { 500 } else { 200 }, v)
        }
        Err(e) => {
            eprintln!("http: handler error: {e:#}");
            http::respond(
                500,
                serde_json::json!({"error": "conversion failed (see function logs)"}),
            )
        }
    }
}

fn run_jobs(cfg: &config::Config, event: event::Event) -> Result<serde_json::Value> {
    match event {
        event::Event::Direct(job) => Ok(serde_json::json!({
            "jobs": [instrumented_job(cfg, Ok(job))?]
        })),
        event::Event::Sqs(records) => run_batch(records, |job| instrumented_job(cfg, job)),
    }
}

/// Every job — direct, SQS record, or HTTP-submitted — goes through here so
/// the per-job outcome counters and duration histogram see all of them,
/// including records that failed to parse (a poison-pill message redelivering
/// until the DLQ must show up as `outcome="error"`, not only in stderr).
fn instrumented_job(cfg: &config::Config, job: Result<event::Job>) -> Result<serde_json::Value> {
    let started = std::time::Instant::now();
    let summary = job.and_then(|job| {
        let summary = catch_job_panic(|| handle_job(cfg, &job));
        match summary {
            Err(err)
                if job.receive_count >= cfg.max_receive_count
                    && err.downcast_ref::<ownership::CheckFailed>().is_none()
                    && may_tombstone(cfg, &job) =>
            {
                tombstone_final_failure(cfg, &job, err)
            }
            other => other,
        }
    });
    let outcome = job_outcome(&summary);
    metrics::histogram!("abgen_lambda_job_duration_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
    metrics::counter!("abgen_lambda_jobs_total", "outcome" => outcome).increment(1);
    summary
}

/// A panic anywhere in a conversion must not unwind past the runtime loop: the
/// process would abort before `emf::flush`, no response would be posted, and
/// the whole SQS batch would redeliver (re-running and re-notifying records
/// that already succeeded). Converted to an `Err`, it becomes a plain
/// batchItemFailure / handler error instead.
fn catch_job_panic(f: impl FnOnce() -> Result<serde_json::Value>) -> Result<serde_json::Value> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(summary) => summary,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .map(str::to_string)
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            Err(anyhow::anyhow!("job panicked: {msg}"))
        }
    }
}

/// Runs an SQS batch and answers in the `ReportBatchItemFailures` format: a
/// failing record is reported by message id and redelivered on its own instead
/// of failing — and so redelivering — every record in the batch.
fn run_batch(
    records: Vec<event::Record>,
    mut run: impl FnMut(Result<event::Job>) -> Result<serde_json::Value>,
) -> Result<serde_json::Value> {
    let mut failures = Vec::new();
    for (i, record) in records.into_iter().enumerate() {
        let label = record
            .message_id
            .clone()
            .unwrap_or_else(|| format!("record {i}"));
        match run(record.job) {
            Ok(summary) => eprintln!("ok {label}: {summary}"),
            Err(err) => {
                eprintln!("failed {label}: {err:#}");
                let Some(id) = record.message_id else {
                    return Err(err.context(format!(
                        "SQS record {i} has no messageId — cannot report a partial-batch failure"
                    )));
                };
                failures.push(serde_json::json!({ "itemIdentifier": id }));
            }
        }
    }
    Ok(serde_json::json!({ "batchItemFailures": failures }))
}

pub(crate) fn job_outcome(summary: &Result<serde_json::Value>) -> &'static str {
    match summary {
        Err(_) => "error",
        Ok(v) if v.get("skipped").is_some() => "skipped",
        Ok(v) if v.get("refused").is_some() => "refused",
        Ok(v) if v.get("tombstoned").is_some() => "tombstoned",
        Ok(v) if v.get("exitCode").and_then(serde_json::Value::as_i64) != Some(0) => "failed",
        Ok(_) => "converted",
    }
}

fn handle_job(cfg: &config::Config, job: &event::Job) -> Result<serde_json::Value> {
    let content_server = job
        .content_server_url
        .as_deref()
        .unwrap_or(&cfg.default_content_server);
    event::validate_content_server(content_server, cfg.allowed_content_server_hosts.as_deref())?;
    if let Some(refused) = check_ownership(cfg, job, content_server)? {
        return Ok(refused);
    }
    let proxy = convert::make_proxy(cfg, content_server);

    let mut summary = convert_asset_bundles(cfg, &proxy, job, content_server)?;
    // A scene's LODs follow its asset bundles in the same job, once those are published
    // and notified. The conversion's result stands whatever the LOD lane says: a LOD
    // failure is logged and reported in the summary, never redelivered. A conversion that
    // reaches this line stands (its exit codes are 0 or the tolerated 12, see
    // `convert::exit_code_tests`); one that failed errored out above, so the lane never runs
    // for it and the redelivery or deployment that converts cleanly is the next attempt.
    if let Some(lods) = lod::follow_up(cfg, &proxy, &job.entity_id, content_server) {
        summary["lods"] = lods;
    }
    // The Bevy variants lane runs for every entity, after its bundles, on the same terms:
    // its failure is logged and reported in the summary and never fails the job.
    if let Some(variants) = bevy::follow_up(cfg, &proxy, &job.entity_id, job.force) {
        summary["bevy"] = variants;
    }
    Ok(summary)
}

/// Before anything is read or written: `Some(summary)` when another content server owns the
/// entity, `None` to go on. A check that cannot tell is an error. Skipped when no owner server
/// is configured or the job's own content server is one of them.
fn check_ownership(
    cfg: &config::Config,
    job: &event::Job,
    content_server: &str,
) -> Result<Option<serde_json::Value>> {
    if cfg.owner_content_servers.is_empty() {
        return Ok(None);
    }
    let own = event::normalize_content_server(content_server);
    if cfg
        .owner_content_servers
        .iter()
        .any(|s| event::normalize_content_server(s) == own)
    {
        return Ok(None);
    }
    let result = ownership::check(
        &ownership::agent(),
        &cfg.owner_content_servers,
        &job.entity_id,
    );
    let outcome = match &result {
        Ok(ownership::Ownership::Owned { .. }) => "owned",
        Ok(ownership::Ownership::Unknown) => "clear",
        Err(_) => "error",
    };
    metrics::counter!("abgen_lambda_ownership_total", "outcome" => outcome).increment(1);
    match result.map_err(|e| e.context(format!("ownership check for {}", job.entity_id)))? {
        ownership::Ownership::Unknown => Ok(None),
        ownership::Ownership::Owned { server } => {
            eprintln!(
                "refused {}: owned by content server {server}; not converted",
                job.entity_id
            );
            Ok(Some(serde_json::json!({
                "entityId": job.entity_id,
                "refused": "owned-by-another-content-server",
                "server": server,
            })))
        }
    }
}

/// Whether a failed job may publish a failure tombstone. A tombstone is a manifest for the
/// entity, so a function with owner servers writes one only for a job the ownership check
/// clears: asked again here because the job may have failed before the check ran, and the
/// receive count that leads here is read from the event itself. A job whose own check could
/// not tell is excluded by its error type before this is asked.
fn may_tombstone(cfg: &config::Config, job: &event::Job) -> bool {
    if cfg.owner_content_servers.is_empty() {
        return true;
    }
    let content_server = job
        .content_server_url
        .as_deref()
        .unwrap_or(&cfg.default_content_server);
    event::validate_content_server(content_server, cfg.allowed_content_server_hosts.as_deref())
        .is_ok()
        && matches!(check_ownership(cfg, job, content_server), Ok(None))
}

/// The asset-bundle half of a conversion job: skip platforms already converted at this
/// version, convert the rest, publish, notify. Returns the job summary.
fn convert_asset_bundles(
    cfg: &config::Config,
    proxy: &std::sync::Arc<abgen::live::Proxy>,
    job: &event::Job,
    content_server: &str,
) -> Result<serde_json::Value> {
    let mut pending: Vec<String> = cfg.platforms.clone();
    // Platforms already converted, each with the lane its manifest names — what the
    // finished event reports for them, since that is where their bundles are.
    let mut already: Vec<(String, String)> = Vec::new();
    if !job.force {
        already = output::already_converted(proxy, cfg, &job.entity_id);
        for (platform, lane) in &already {
            eprintln!(
                "skip: {} {platform} already converted at {lane}",
                job.entity_id
            );
        }
        pending.retain(|platform| !already.iter().any(|(done, _)| done == platform));
        if pending.is_empty() {
            let finished: Vec<notify::Finished> = already
                .iter()
                .map(|(p, lane)| notify::Finished::already_converted(p, lane))
                .collect();
            let notified = notify::send_finished(&job.entity_id, content_server, &finished)?;
            return Ok(serde_json::json!({
                "entityId": job.entity_id, "skipped": "already-converted", "notified": notified
            }));
        }
    } else {
        for platform in &cfg.platforms {
            if let Some(key) = output::converted_marker_key(proxy, cfg, &job.entity_id, platform) {
                abgen::rediscache::forget(&key);
            }
        }
    }

    let agent = catalyst::agent();
    let entity_doc = catalyst::fetch_entity(&agent, content_server, &job.entity_id)?;
    // The lane this build writes the pending platforms under (`Proxy::version_for`):
    // the scene lane for scenes, the wearable lane for everything else.
    let built_lane = proxy
        .version_for(output::entity_type(&entity_doc))
        .to_string();

    let outcome = convert::convert_entity(cfg, proxy, &job.entity_id, content_server, &pending)?;

    metrics::counter!("abgen_lambda_texencode_cache_total", "outcome" => "hit")
        .increment(outcome.cache_hits);
    metrics::counter!("abgen_lambda_texencode_cache_total", "outcome" => "miss")
        .increment(outcome.cache_misses);
    for p in &outcome.platforms {
        metrics::counter!("abgen_lambda_bundles_total", "platform" => p.platform.clone())
            .increment(p.built.len() as u64);
    }

    let published = publish_forget_notify(
        // A Worlds deployment's satellite record follows the upload it describes and
        // precedes notify: a failed notify is redelivered as already converted, which would
        // never write it. Genesis City records are the LOD lane's (`lod::record_reuse_miss`).
        || {
            let upload = output::publish(cfg, &agent, proxy, &entity_doc, &outcome)?;
            let record =
                satellite::on_conversion(proxy, &entity_doc, &job.entity_id, content_server);
            Ok((upload, record))
        },
        || {
            if job.force {
                for platform in &cfg.platforms {
                    if let Some(key) =
                        output::converted_marker_key(proxy, cfg, &job.entity_id, platform)
                    {
                        abgen::rediscache::forget(&key);
                    }
                }
            }
        },
        || {
            let mut finished: Vec<notify::Finished> = outcome
                .platforms
                .iter()
                .map(|p| notify::Finished {
                    platform: &p.platform,
                    status_code: p.exit_code,
                    version: built_lane.clone(),
                })
                .collect();
            finished.extend(
                already
                    .iter()
                    .map(|(p, lane)| notify::Finished::already_converted(p, lane)),
            );
            notify::send_finished(&job.entity_id, content_server, &finished)
        },
    );
    if !cfg.keep_output {
        let _ = std::fs::remove_dir_all(&outcome.cid_dir);
    }
    let ((upload, satellite_rebuild), notified) = published?;

    eprintln!(
        "done: {} platforms={} exitCode={} texcache hits={} misses={}",
        outcome.entity_id,
        outcome
            .platforms
            .iter()
            .map(|p| format!("{}:{}", p.platform, p.built.len()))
            .collect::<Vec<_>>()
            .join(","),
        outcome.exit_code(),
        outcome.cache_hits,
        outcome.cache_misses,
    );

    let mut summary = serde_json::json!({
        "entityId": outcome.entity_id,
        "contentServer": outcome.content_server,
        "exitCode": outcome.exit_code(),
        "platforms": outcome.platforms.iter().map(|p| serde_json::json!({
            "platform": p.platform,
            "bundles": p.built.len(),
            "exitCode": p.exit_code,
        })).collect::<Vec<_>>(),
        "texEncodeCache": { "hits": outcome.cache_hits, "misses": outcome.cache_misses },
        "upload": upload,
        "notified": notified,
    });
    // Only a record that exists is named: a city scene's comes from the LOD lane, and a
    // world's put may have failed.
    if let Some(key) = satellite_rebuild {
        summary["satelliteRebuildRecord"] = serde_json::json!(key);
    }
    Ok(summary)
}

/// Converted platforms re-notify 13 with the lane their manifest names: if notify
/// itself was the repeated failure, this pass is the registry's last chance to hear
/// about them. Tombstoned platforms report the lane the tombstone was written under.
fn tombstone_statuses<'a>(
    cfg: &config::Config,
    outcomes: &'a [output::TombstoneOutcome],
) -> Vec<notify::Finished<'a>> {
    outcomes
        .iter()
        .map(|o| match &o.converted_lane {
            Some(lane) => notify::Finished {
                platform: &o.platform,
                status_code: notify::STATUS_ALREADY_CONVERTED,
                version: lane.clone(),
            },
            None => notify::Finished {
                platform: &o.platform,
                status_code: notify::STATUS_UNEXPECTED_ERROR,
                version: cfg.version.clone(),
            },
        })
        .collect()
}

/// Never embed an event-supplied URL that failed validation — it may be
/// exactly what the job failed on.
fn tombstone_content_server<'a>(cfg: &'a config::Config, job: &'a event::Job) -> &'a str {
    job.content_server_url
        .as_deref()
        .filter(|cs| {
            event::validate_content_server(cs, cfg.allowed_content_server_hosts.as_deref()).is_ok()
        })
        .unwrap_or(&cfg.default_content_server)
}

/// Last SQS delivery before the DLQ: publish an `exitCode: 5` tombstone per
/// unconverted platform, notify, ack — prod publishes manifest+event on every
/// terminal outcome. Errors return the *original* failure, so a tombstone
/// that cannot land still dead-letters.
fn tombstone_final_failure(
    cfg: &config::Config,
    job: &event::Job,
    err: anyhow::Error,
) -> Result<serde_json::Value> {
    eprintln!(
        "final attempt ({}/{}) failed for {}: {err:#} — publishing failure tombstone",
        job.receive_count, cfg.max_receive_count, job.entity_id
    );
    let content_server = tombstone_content_server(cfg, job);
    // catalyst_url goes unused here — this path only writes to space.
    let proxy = convert::make_proxy(cfg, content_server);
    if !proxy.space_configured() {
        return Err(err.context("no space configured — cannot publish a failure tombstone"));
    }
    let outcomes =
        match output::publish_failure_tombstones(cfg, &proxy, &job.entity_id, content_server) {
            Ok(t) => t,
            Err(e) => return Err(err.context(format!("{e:#}"))),
        };
    let tombstoned: Vec<&str> = outcomes
        .iter()
        .filter(|o| o.converted_lane.is_none())
        .map(|o| o.platform.as_str())
        .collect();
    let finished = tombstone_statuses(cfg, &outcomes);
    let notified = match notify::send_finished(&job.entity_id, content_server, &finished) {
        Ok(n) => n,
        Err(e) => return Err(err.context(format!("{e:#}"))),
    };
    Ok(serde_json::json!({
        "entityId": job.entity_id,
        "exitCode": notify::STATUS_UNEXPECTED_ERROR,
        "tombstoned": tombstoned,
        "error": format!("{err:#}"),
        "notified": notified,
    }))
}

/// Sequences the terminal steps of a conversion: `forget` runs immediately
/// after a successful publish and before `notify`, and runs even when notify
/// then fails — a stale converted-ok marker must never outlive a publish
/// because SNS was slow or down.
fn publish_forget_notify<U>(
    publish: impl FnOnce() -> Result<U>,
    forget: impl FnOnce(),
    notify: impl FnOnce() -> Result<bool>,
) -> Result<(U, bool)> {
    let upload = publish()?;
    forget();
    notify().map(|notified| (upload, notified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Explicit config so no test depends on ambient env vars (`ENABLE_LODS=1`
    /// once sent the lod tests below through the real network-touching lane).
    fn test_cfg() -> config::Config {
        config::Config {
            platforms: vec!["windows".to_string(), "mac".to_string()],
            version: "v49".to_string(),
            wearable_version: "v49w".to_string(),
            cache_dir: "/tmp/cache".to_string(),
            default_content_server: "https://peer.decentraland.org/content".to_string(),
            out_root: std::path::PathBuf::from("/tmp/out"),
            keep_output: false,
            allowed_content_server_hosts: None,
            http_secret: None,
            lods_enabled: false,
            bevy_enabled: false,
            max_receive_count: 3,
            owner_content_servers: Vec::new(),
            lod_levels: vec![1],
        }
    }

    #[test]
    fn parent_memory_access_is_opt_in() {
        for refuse in [None, Some(""), Some("refuse"), Some(" REFUSE ")] {
            assert!(!parent_memory_policy(refuse).unwrap(), "{refuse:?}");
        }
        assert!(parent_memory_policy(Some("accept")).unwrap());
        assert!(parent_memory_policy(Some(" Accept ")).unwrap());
        for bad in ["yes", "1", "true", "allow"] {
            assert!(parent_memory_policy(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn scenerun_needs_an_allowlist() {
        let mut cfg = test_cfg();
        assert!(scenerun_preflight(&cfg).is_err());
        cfg.allowed_content_server_hosts = Some(vec![]);
        assert!(scenerun_preflight(&cfg).is_err());
        cfg.allowed_content_server_hosts = Some(vec!["peer.decentraland.org".into()]);
        assert!(scenerun_preflight(&cfg).is_ok());
    }

    #[test]
    fn scenerun_mode_only_runs_scenerun_requests() {
        let mut cfg = test_cfg();
        cfg.allowed_content_server_hosts = Some(vec!["peer.decentraland.org".into()]);
        for event in [
            json!({"Records": [{"messageId": "m1", "body": "{}"}]}),
            json!({"entityId": "bafkreiexample", "contentServerUrls": ["https://peer.decentraland.org/content"]}),
            http_post(&json!({"entityId": "bafkreiexample"}), "x"),
        ] {
            let err = handle_scenerun(&cfg, &event).unwrap_err();
            assert!(err.to_string().contains("scenerun requests only"), "{err}");
        }
        // A scenerun request for a host outside the allowlist is refused before any fetch.
        let request = json!({
            "abgenScenerun": 2,
            "projection": abgen::lodgen::scenerun::crdt::projection_id(),
            "contentServer": "https://evil.example.org/content",
            "entity": {"id": "bafkreiexample", "type": "scene", "pointers": ["0,0"], "content": [], "metadata": {}},
        });
        let err = handle_scenerun(&cfg, &request).unwrap_err();
        assert!(
            err.to_string().contains("ALLOWED_CONTENT_SERVER_HOSTS"),
            "{err}"
        );
    }

    fn http_post(body: &serde_json::Value, secret: &str) -> serde_json::Value {
        json!({
            "version": "2.0",
            "requestContext": {"http": {"method": "POST", "path": "/"}},
            "headers": {"x-abgen-secret": secret},
            "body": body.to_string(),
            "isBase64Encoded": false,
        })
    }

    fn record(message_id: Option<&str>, entity_id: &str) -> event::Record {
        event::Record {
            message_id: message_id.map(str::to_string),
            job: Ok(event::Job {
                entity_id: entity_id.to_string(),
                content_server_url: None,
                force: false,
                receive_count: 1,
            }),
        }
    }

    fn run(records: Vec<event::Record>, failing: &[&str]) -> Result<serde_json::Value> {
        let failing: Vec<String> = failing.iter().map(|s| s.to_string()).collect();
        run_batch(records, |job| {
            let job = job?;
            if failing.contains(&job.entity_id) {
                anyhow::bail!("boom");
            }
            Ok(json!({ "entityId": job.entity_id }))
        })
    }

    #[test]
    fn reports_no_failures_when_every_record_succeeds() {
        let batch = vec![
            record(Some("m-1"), "bafkone"),
            record(Some("m-2"), "bafktwo"),
        ];
        assert_eq!(run(batch, &[]).unwrap(), json!({"batchItemFailures": []}));
    }

    #[test]
    fn reports_only_the_failing_records() {
        let batch = vec![
            record(Some("m-1"), "bafkone"),
            record(Some("m-2"), "bafktwo"),
            record(Some("m-3"), "bafkthree"),
        ];
        assert_eq!(
            run(batch, &["bafktwo"]).unwrap(),
            json!({"batchItemFailures": [{"itemIdentifier": "m-2"}]})
        );
    }

    #[test]
    fn reports_records_that_failed_to_parse() {
        let batch = vec![
            event::Record {
                message_id: Some("m-1".into()),
                job: Err(anyhow::anyhow!("body is not JSON")),
            },
            record(Some("m-2"), "bafktwo"),
        ];
        assert_eq!(
            run(batch, &[]).unwrap(),
            json!({"batchItemFailures": [{"itemIdentifier": "m-1"}]})
        );
    }

    #[test]
    fn fails_the_invocation_when_a_failed_record_has_no_message_id() {
        let batch = vec![record(None, "bafkone")];
        assert!(run(batch, &["bafkone"]).is_err());
    }

    #[test]
    fn legacy_lod_records_are_reported_as_failures_not_converted() {
        // A `lods` message names no content server, so it is a parse failure like any
        // other malformed record: reported by message id, never handled as a job.
        let cfg = test_cfg();
        let body = json!({"entity": {"entityId": "bafklod789"}, "lods": ["https://x/lod0.glb"]});
        let e = json!({"Records": [{"messageId": "m-1", "body": body.to_string()}]});
        assert_eq!(
            handle(&cfg, &e).unwrap(),
            json!({"batchItemFailures": [{"itemIdentifier": "m-1"}]})
        );
    }

    #[test]
    fn forget_runs_after_publish_and_before_notify_even_when_notify_fails() {
        use std::cell::RefCell;
        let log: RefCell<Vec<&str>> = RefCell::new(Vec::new());
        let result = publish_forget_notify(
            || {
                log.borrow_mut().push("publish");
                Ok(1)
            },
            || log.borrow_mut().push("forget"),
            || {
                log.borrow_mut().push("notify");
                anyhow::bail!("sns down")
            },
        );
        assert!(result.is_err());
        assert_eq!(*log.borrow(), vec!["publish", "forget", "notify"]);

        let log: RefCell<Vec<&str>> = RefCell::new(Vec::new());
        let (upload, notified) = publish_forget_notify(
            || {
                log.borrow_mut().push("publish");
                Ok(2)
            },
            || log.borrow_mut().push("forget"),
            || {
                log.borrow_mut().push("notify");
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!((upload, notified), (2, true));
        assert_eq!(*log.borrow(), vec!["publish", "forget", "notify"]);
    }

    #[test]
    fn failed_publish_skips_forget_and_notify() {
        let log: std::cell::RefCell<Vec<&str>> = std::cell::RefCell::new(Vec::new());
        let r: Result<(i32, bool)> = publish_forget_notify(
            || {
                log.borrow_mut().push("publish");
                anyhow::bail!("s3 down")
            },
            || log.borrow_mut().push("forget"),
            || {
                log.borrow_mut().push("notify");
                Ok(true)
            },
        );
        assert!(r.is_err());
        assert_eq!(*log.borrow(), vec!["publish"]);
    }

    #[test]
    fn http_unrecognized_shape_is_a_400() {
        let mut cfg = test_cfg();
        cfg.http_secret = Some("s3cret".to_string());
        let resp = handle(&cfg, &http_post(&json!({"foo": 1}), "s3cret")).unwrap();
        assert_eq!(resp["statusCode"], 400);
        assert!(
            resp["body"]
                .as_str()
                .unwrap()
                .contains("unrecognized event shape"),
            "{resp}"
        );
    }

    #[test]
    fn http_records_body_with_a_failing_record_is_a_500() {
        let mut cfg = test_cfg();
        cfg.http_secret = Some("s3cret".to_string());
        let body = json!({"Records": [{"messageId": "m-1", "body": "not json"}]});
        let resp = handle(&cfg, &http_post(&body, "s3cret")).unwrap();
        assert_eq!(resp["statusCode"], 500);
        let inner: serde_json::Value =
            serde_json::from_str(resp["body"].as_str().unwrap()).unwrap();
        assert_eq!(
            inner["batchItemFailures"],
            json!([{"itemIdentifier": "m-1"}])
        );
    }

    #[test]
    fn http_500_body_is_generic_not_the_error_chain() {
        let mut cfg = test_cfg();
        cfg.http_secret = Some("s3cret".to_string());
        cfg.allowed_content_server_hosts = Some(vec!["peer.decentraland.org".to_string()]);
        let body = json!({
            "entityId": "bafkabc123",
            "contentServerUrl": "https://evil.example.com/content"
        });
        let resp = handle(&cfg, &http_post(&body, "s3cret")).unwrap();
        assert_eq!(resp["statusCode"], 500);
        let text = resp["body"].as_str().unwrap();
        assert!(!text.contains("evil.example.com"), "{text}");
        assert!(text.contains("see function logs"), "{text}");
    }

    #[test]
    fn content_server_scheme_validation_applies_without_an_allowlist() {
        let cfg = test_cfg();
        assert!(cfg.allowed_content_server_hosts.is_none());
        let e = json!({"entityId": "bafkabc123", "contentServerUrl": "http://10.0.3.7:8500"});
        let err = handle(&cfg, &e).unwrap_err();
        assert!(format!("{err:#}").contains("https required"), "{err:#}");
    }

    /// Validation-failure jobs, so both paths stay network-free; with no
    /// space configured the final attempt must still fail into the DLQ.
    #[test]
    fn tombstone_engages_only_on_the_final_receive() {
        let _env = crate::convert::TEST_SPACE_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cfg = test_cfg();
        let job = |receive_count| event::Job {
            entity_id: "bafktomb01".to_string(),
            content_server_url: Some("http://10.0.3.7:8500".to_string()),
            force: false,
            receive_count,
        };

        let err = instrumented_job(&cfg, Ok(job(2))).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("https required"), "{text}");
        assert!(!text.contains("tombstone"), "{text}");

        let err = instrumented_job(&cfg, Ok(job(3))).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("cannot publish a failure tombstone"),
            "{text}"
        );
        assert!(text.contains("https required"), "{text}");
    }

    /// With owner servers set, a job that fails before the ownership check never reaches the
    /// tombstone path, whatever receive count its event claims. Validation fails first, so
    /// no request is sent.
    #[test]
    fn a_job_the_ownership_check_did_not_clear_is_never_tombstoned() {
        let _env = crate::convert::TEST_SPACE_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cfg = test_cfg();
        cfg.owner_content_servers = vec!["https://owner.example/content".to_string()];
        let job = event::Job {
            entity_id: "bafktomb02".to_string(),
            content_server_url: Some("http://10.0.3.7:8500".to_string()),
            force: false,
            receive_count: 3,
        };
        let err = instrumented_job(&cfg, Ok(job)).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("https required"), "{text}");
        assert!(!text.contains("tombstone"), "{text}");
    }

    #[test]
    fn catch_job_panic_converts_panics_to_errors() {
        assert_eq!(catch_job_panic(|| Ok(json!(1))).unwrap(), json!(1));
        let err = catch_job_panic(|| panic!("boom {}", 1)).unwrap_err();
        assert!(format!("{err}").contains("job panicked: boom 1"), "{err}");
        let err = catch_job_panic(|| anyhow::bail!("plain error")).unwrap_err();
        assert_eq!(format!("{err}"), "plain error");
    }

    #[test]
    fn a_panicking_record_becomes_a_batch_item_failure() {
        let batch = vec![
            record(Some("m-1"), "bafkboom"),
            record(Some("m-2"), "bafkok"),
        ];
        let out = run_batch(batch, |job| {
            catch_job_panic(|| {
                let job = job?;
                if job.entity_id == "bafkboom" {
                    panic!("unwrap oops");
                }
                Ok(json!({"entityId": job.entity_id, "exitCode": 0}))
            })
        })
        .unwrap();
        assert_eq!(
            out,
            json!({"batchItemFailures": [{"itemIdentifier": "m-1"}]})
        );
    }

    #[test]
    fn job_outcome_classification() {
        assert_eq!(job_outcome(&Err(anyhow::anyhow!("x"))), "error");
        assert_eq!(
            job_outcome(&Ok(json!({"skipped": "already-converted"}))),
            "skipped"
        );
        assert_eq!(
            job_outcome(&Ok(json!({"refused": "owned-by-another-content-server"}))),
            "refused"
        );
        assert_eq!(job_outcome(&Ok(json!({"exitCode": 1}))), "failed");
        assert_eq!(job_outcome(&Ok(json!({"exitCode": 0}))), "converted");
        assert_eq!(job_outcome(&Ok(json!({"entityId": "e"}))), "failed");
        assert_eq!(
            job_outcome(&Ok(json!({"exitCode": 5, "tombstoned": ["mac"]}))),
            "tombstoned"
        );
    }

    #[test]
    fn tombstone_statuses_map_5_for_failed_and_13_for_converted() {
        let cfg = test_cfg();
        let outcomes = vec![
            output::TombstoneOutcome {
                platform: "windows".to_string(),
                converted_lane: Some("v49w".to_string()),
            },
            output::TombstoneOutcome {
                platform: "mac".to_string(),
                converted_lane: None,
            },
        ];
        let finished = tombstone_statuses(&cfg, &outcomes);
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[0].platform, "windows");
        assert_eq!(finished[0].status_code, notify::STATUS_ALREADY_CONVERTED);
        // The converted platform reports the lane its manifest names, not a default.
        assert_eq!(finished[0].version, "v49w");
        assert_eq!(finished[1].platform, "mac");
        assert_eq!(finished[1].status_code, notify::STATUS_UNEXPECTED_ERROR);
        // The tombstone was written under the scene lane, so that is what it reports.
        assert_eq!(finished[1].version, "v49");
    }

    #[test]
    fn tombstone_never_embeds_an_invalid_content_server() {
        let mut cfg = test_cfg();
        cfg.allowed_content_server_hosts = Some(vec!["peer.decentraland.org".to_string()]);
        let job = |url: Option<&str>| event::Job {
            entity_id: "bafkurl001".to_string(),
            content_server_url: url.map(str::to_string),
            force: false,
            receive_count: 3,
        };
        let ok = "https://peer.decentraland.org/content";
        assert_eq!(tombstone_content_server(&cfg, &job(Some(ok))), ok);
        for bad in ["http://10.0.3.7:8500", "https://evil.example.com"] {
            assert_eq!(
                tombstone_content_server(&cfg, &job(Some(bad))),
                cfg.default_content_server
            );
        }
        assert_eq!(
            tombstone_content_server(&cfg, &job(None)),
            cfg.default_content_server
        );
    }

    /// A record whose body fails to parse must still hit the per-job metrics
    /// (`abgen_lambda_jobs_total{outcome="error"}`) — a poison-pill message
    /// redelivering to the DLQ was previously invisible in EMF.
    #[test]
    fn parse_failures_are_counted_in_job_metrics() {
        use metrics::{
            Counter, CounterFn, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString,
            Unit,
        };
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};

        type Registered = (String, Vec<(String, String)>, Arc<AtomicU64>);
        #[derive(Default)]
        struct Capture {
            counters: Mutex<Vec<Registered>>,
        }
        struct Count(Arc<AtomicU64>);
        impl CounterFn for Count {
            fn increment(&self, v: u64) {
                self.0.fetch_add(v, Ordering::Relaxed);
            }
            fn absolute(&self, v: u64) {
                self.0.store(v, Ordering::Relaxed);
            }
        }
        impl Recorder for Capture {
            fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
            fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
            fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
            fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
                let cell = Arc::new(AtomicU64::new(0));
                self.counters.lock().unwrap().push((
                    key.name().to_string(),
                    key.labels()
                        .map(|l| (l.key().to_string(), l.value().to_string()))
                        .collect(),
                    cell.clone(),
                ));
                Counter::from_arc(Arc::new(Count(cell)))
            }
            fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
                Gauge::noop()
            }
            fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
                Histogram::noop()
            }
        }

        let capture = Capture::default();
        let cfg = test_cfg();
        let summary = metrics::with_local_recorder(&capture, || {
            instrumented_job(&cfg, Err(anyhow::anyhow!("body is not JSON")))
        });
        assert!(summary.is_err());
        let counters = capture.counters.lock().unwrap();
        let (_, _, count) = counters
            .iter()
            .find(|(name, labels, _)| {
                name == "abgen_lambda_jobs_total"
                    && labels.iter().any(|(k, v)| k == "outcome" && v == "error")
            })
            .expect("jobs_total{outcome=error} must be registered");
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
