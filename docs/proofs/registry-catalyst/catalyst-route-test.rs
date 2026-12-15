use super::*;

#[tokio::test]
async fn published_registry_cutover() {
    let registry_url = std::env::var("PROOF_REGISTRY").expect("start the abgen proof runner");
    let fixture_origin = std::env::var("PROOF_ORIGIN").unwrap();
    let root = std::path::PathBuf::from(std::env::var_os("PROOF_FIXTURE").unwrap());
    let fixtures: Vec<Value> =
        serde_json::from_slice(&std::fs::read(root.join("fixture.json")).unwrap()).unwrap();
    let mut sources = Sources {
        lists: String::new(),
        denylist: String::new(),
        feature_flags: String::new(),
        registry: registry_url,
        ab_cdn: format!("{fixture_origin}/legacy"),
        satellite_maps: String::new(),
    };
    let first = &fixtures[0]["platforms"]["windows"]["object"];
    let first_path = format!("/ab-cdn{}", first.as_str().unwrap());
    let mut settings = Settings::for_tests(sources.clone());
    settings.ab_cdn_results = format!("{fixture_origin}/dcl-dev");
    let blocked = node_without_db(settings).await;
    let (status, _, _) = call(&router(blocked.state.clone()), "GET", &first_path, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    println!("Unavailable legacy origin selected first: GET {first_path} -> 502");

    sources.ab_cdn.clear();
    let mut settings = Settings::for_tests(sources);
    settings.ab_cdn_results = format!("{fixture_origin}/dcl-dev");
    let node = node_without_db(settings).await;
    let app = router(node.state.clone());
    let pointers = fixtures
        .iter()
        .map(|case| &case["pointer"])
        .collect::<Vec<_>>();
    let active = "/asset-bundle-registry/entities/active";
    let payload = json!({"pointers":pointers});
    for endpoint in ["versions", "active"] {
        let path = format!("/asset-bundle-registry/entities/{endpoint}");
        let (status, rows) = call_json(&app, "POST", &path, Some(payload.clone())).await;
        assert_eq!(status, StatusCode::OK, "{path}: {rows}");
        assert_eq!(rows.as_array().unwrap().len(), fixtures.len(), "{rows}");
        for fixture in &fixtures {
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| {
                    row["pointers"]
                        .as_array()
                        .unwrap()
                        .contains(&fixture["pointer"])
                })
                .unwrap();
            if endpoint == "active" {
                assert_eq!(row["id"], fixture["id"]);
            }
            for (platform, files) in fixture["platforms"].as_object().unwrap() {
                let manifest_bytes =
                    std::fs::read(root.join(files["manifestFile"].as_str().unwrap())).unwrap();
                let manifest: Value = serde_json::from_slice(&manifest_bytes).unwrap();
                assert_eq!(
                    row["versions"]["assets"][platform]["version"],
                    fixture["expected"]
                );
                assert_eq!(
                    row["versions"]["assets"][platform]["buildDate"],
                    manifest["date"]
                );
                assert_eq!(row["bundles"]["assets"][platform], "complete");
                if endpoint == "active" {
                    for (name, expected) in [
                        ("manifest", manifest_bytes),
                        (
                            "object",
                            std::fs::read(root.join(files["objectFile"].as_str().unwrap()))
                                .unwrap(),
                        ),
                    ] {
                        let path = format!("/ab-cdn{}", files[name].as_str().unwrap());
                        let (status, headers, body) = call(&app, "GET", &path, None).await;
                        assert_eq!(status, StatusCode::OK, "{path}");
                        assert_eq!(body, expected, "{path}");
                        assert_eq!(headers["x-ab-cdn-source"], "upstream", "{path}");
                        if name == "object" {
                            node.state.ab_cdn.landed().await;
                            let (status, headers, body) = call(&app, "GET", &path, None).await;
                            assert_eq!(status, StatusCode::OK, "{path}");
                            assert_eq!(body, expected, "{path}");
                            assert_eq!(headers["x-ab-cdn-source"], "store", "{path}");
                            println!(
                                "Cold and warm {platform} {} bytes and SHA-256 {}",
                                fixture["expected"], files["hash"]
                            );
                        }
                    }
                }
            }
        }
        println!("{path} -> 200 with both published versions");
    }

    node.state
        .content
        .denylist
        .add(fixtures[0]["id"].as_str().unwrap());
    let (status, rows) = call_json(&app, "POST", active, Some(payload)).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["id"], fixtures[1]["id"]);
    println!("Catalyst active-entity denylist removes the forbidden row");

    let (status, rows) = call_json(
        &app,
        "POST",
        active,
        Some(json!({"pointers":["95,95","96,95"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(rows, json!([]));
    println!("Missing and failed manifests -> 200 with no advertised entity");

    let (status, body) = call_json(&app, "POST", active, Some(json!({"pointers":["97,95"]}))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    let (status, rows) = call_json(&app, "POST", active, Some(json!({"pointers":["97,95"]}))).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(
        rows[0]["versions"]["assets"]["windows"]["version"], "v1010",
        "{rows}"
    );
    assert_eq!(
        rows[0]["versions"]["assets"]["mac"]["version"], "",
        "{rows}"
    );
    println!("Manifest origin HTTP 503 -> 502, next lookup recovers without a restart");

    let (_, _, _) = call(&app, "GET", &first_path, None).await;
    let wrong = first_path.replace("/v1002/", "/v1003/");
    let (status, _, _) = call(&app, "GET", &wrong, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    println!("Wrong version key still returns 404 with fallback removed");
}
