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

    let mut batch: Vec<_> = (0..1000).map(|i| format!("{i},1000")).collect();
    batch[0] = fixtures[0]["pointer"].as_str().unwrap().into();
    batch.push(fixtures[1]["pointer"].as_str().unwrap().into());
    let (status, rows) = call_json(&app, "POST", active, Some(json!({"pointers": batch}))).await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for case in &fixtures {
        assert!(rows.iter().any(|row| row["id"] == case["id"]));
    }
    println!("1,001 ordinary selectors resolve across Catalyst's content batch limit");

    let grid: Vec<_> = (-150..=150)
        .flat_map(|x| (-150..=150).map(move |y| format!("{x},{y}")))
        .collect();
    let (status, rows) = call_json(
        &app,
        "POST",
        &format!("{active}?world_name=test.dcl.eth"),
        Some(json!({"pointers": grid})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 17, "{rows:?}");
    assert!(rows
        .iter()
        .all(|row| row["versions"]["assets"]["windows"]["version"] == "v1020"));
    println!(
        "90,601 world selectors reach the real worlds resolver and return its 17 published scenes"
    );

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

    let (status, rows) = call_json(
        &app,
        "POST",
        active,
        Some(json!({"pointers":[fixtures[1]["pointer"], "97,95"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["id"], fixtures[1]["id"]);
    let (status, body) = call_json(&app, "POST", active, Some(json!({"pointers":["97,95"]}))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(3_100)).await;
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
    println!("Manifest 503 preserves healthy rows, returns 502 alone and recovers after the short cache window");

    let (_, _, _) = call(&app, "GET", &first_path, None).await;
    let wrong = first_path.replace("/v1002/", "/v1003/");
    let (status, _, _) = call(&app, "GET", &wrong, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    println!("Wrong version key still returns 404 with fallback removed");

    // This real org-only pointer is outside the local content fixture.
    let org_only = json!({"pointers":["-105,-12"]});
    for endpoint in ["active", "versions"] {
        let path = format!("/asset-bundle-registry/entities/{endpoint}");
        let (status, rows) = call_json(&app, "POST", &path, Some(org_only.clone())).await;
        assert_eq!(status, StatusCode::OK, "{rows}");
        assert_eq!(rows, json!([]));
    }
    let path =
        "/ab-cdn/manifest/bafkreic3vcmajgnnfhnftqdscrqdoclndfry5nbibo74m4wcyg2bkppqky_windows.json";
    let (status, _, _) = call(&app, "GET", path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, rows) = call_json(
        &app,
        "POST",
        &format!("{active}?world_name=upstream-only.dcl.eth"),
        Some(json!({"pointers":[fixtures[0]["pointer"]]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(rows, json!([]));
    println!("The org-only pointer, world and bundle manifest stay absent");
}
