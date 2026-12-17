use super::*;

#[test]
fn parse_connect_uri_accepts_canonical_https_and_loopback_ip_http() {
    let cases = [
        (
            "agentscm://connect?hub=https://app.agentscm.ai",
            "https://app.agentscm.ai",
        ),
        (
            "agentscm://connect?hub=https%3A%2F%2FAPP.AGENTSCM.AI%3A443%2F",
            "https://app.agentscm.ai",
        ),
        (
            "agentscm://connect/?hub=https://dogfood.agentscm.dev",
            "https://dogfood.agentscm.dev",
        ),
        (
            "agentscm://connect?hub=https://hub.corp.example:8443/",
            "https://hub.corp.example:8443",
        ),
        (
            "agentscm://connect?hub=http://127.0.0.1:7332",
            "http://127.0.0.1:7332",
        ),
        (
            "agentscm://connect?hub=http://[::1]:7332",
            "http://[::1]:7332",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_connect_uri(input).unwrap(),
            expected,
            "failed for {input}"
        );
    }
}

#[test]
fn parse_connect_uri_rejects_tokens_userinfo_paths_fragments_localhost_and_evil_urls() {
    let secret = "tok_super_secret_should_never_echo";
    let token_uri = format!("agentscm://connect?hub=https://app.agentscm.ai&token={secret}");
    let err = parse_connect_uri(&token_uri).unwrap_err().to_string();
    assert!(
        !err.contains(secret),
        "error message leaked secret query value: {err}"
    );

    let rejected = [
        // Missing or empty hub
        "agentscm://connect",
        "agentscm://connect?",
        "agentscm://connect?hub=",
        // Duplicate or extra query params
        "agentscm://connect?hub=https://app.agentscm.ai&code=abc",
        "agentscm://connect?hub=https://app.agentscm.ai&hub=https://evil.example",
        // Wrong scheme, host, port, path, fragment, userinfo on outer URI
        "https://connect?hub=https://app.agentscm.ai",
        "agentscm://other?hub=https://app.agentscm.ai",
        "agentscm://connect:443?hub=https://app.agentscm.ai",
        "agentscm://connect/extra?hub=https://app.agentscm.ai",
        "agentscm://user:pass@connect?hub=https://app.agentscm.ai",
        "agentscm://connect?hub=https://app.agentscm.ai#frag",
        // Userinfo, path, traversal, query, fragment, backslash in hub origin
        "agentscm://connect?hub=https://user:pass@app.agentscm.ai",
        "agentscm://connect?hub=https://token@evil.example",
        "agentscm://connect?hub=https://app.agentscm.ai/api/v1",
        "agentscm://connect?hub=https://app.agentscm.ai/foo/..",
        "agentscm://connect?hub=https%3A%2F%2Fapp.agentscm.ai%3Ftoken%3Dleak",
        "agentscm://connect?hub=https%3A%2F%2Fapp.agentscm.ai%23frag",
        "agentscm://connect?hub=https%3A%2F%2Fapp.agentscm.ai%5C%40evil.example",
        // Non-HTTPS remote, non-IP localhost, or dangerous schemes
        "agentscm://connect?hub=http://localhost:7332",
        "agentscm://connect?hub=http://localhost",
        "agentscm://connect?hub=http://app.agentscm.ai",
        "agentscm://connect?hub=http://evil.example:7332",
        "agentscm://connect?hub=http://192.168.1.10:7332",
        "agentscm://connect?hub=javascript:alert(1)",
        "agentscm://connect?hub=file:///etc/passwd",
        "agentscm://connect?hub=https://app.agentscm.ai.",
        // Control chars and whitespace
        "agentscm://connect?hub=https://app.agentscm.ai\r\nX-Injected:1",
        "agentscm://connect?hub=https://app.agentscm.ai%00",
        "agentscm://connect?hub=https://app.agentscm.ai ",
    ];

    for bad in rejected {
        assert!(
            parse_connect_uri(bad).is_err(),
            "expected rejection for: {bad:?}"
        );
    }

    let oversized = format!(
        "agentscm://connect?hub=https://{}.example",
        "a".repeat(MAX_URI_BYTES)
    );
    assert!(parse_connect_uri(&oversized).is_err());
}

#[test]
fn classify_origin_enforces_first_party_mdm_known_session_and_confirmation() {
    let known = vec![
        "https://known.example:443/".to_owned(),
        "http://127.0.0.1:7332".to_owned(),
    ];
    let mdm = Some("https://MDM.CORP.EXAMPLE/");

    // First-party exact and wildcard subdomains
    assert_eq!(
        classify_origin("https://app.agentscm.ai", mdm, &known),
        OriginTrust::TrustedFirstParty
    );
    assert_eq!(
        classify_origin("https://dogfood.agentscm.dev", mdm, &known),
        OriginTrust::TrustedFirstParty
    );
    assert_eq!(
        classify_origin("https://team.eu.agentscm.dev", mdm, &known),
        OriginTrust::TrustedFirstParty
    );
    assert!(OriginTrust::TrustedFirstParty.is_auto_trusted());

    // Spoofed or non-default-port first-party lookalikes require confirmation
    for untrusted in [
        "https://app.agentscm.ai:8443",
        "https://evil-app.agentscm.ai",
        "https://app.agentscm.ai.evil.com",
        "https://evilagentscm.dev",
        "https://agentscm.dev",
        "https://unknown.example",
        "http://127.0.0.1:9999",
    ] {
        let trust = classify_origin(untrusted, mdm, &known);
        assert_eq!(
            trust,
            OriginTrust::RequiresConfirmation,
            "expected RequiresConfirmation for {untrusted}"
        );
        assert!(!trust.is_auto_trusted());
    }

    // MDM match
    assert_eq!(
        classify_origin("https://mdm.corp.example", mdm, &known),
        OriginTrust::TrustedMdm
    );
    // Known session / connection match
    assert_eq!(
        classify_origin("https://known.example", mdm, &known),
        OriginTrust::TrustedKnownSession
    );
    assert_eq!(
        classify_origin("http://127.0.0.1:7332", mdm, &known),
        OriginTrust::TrustedKnownSession
    );

    // Precedence: first-party beats MDM, MDM beats known session
    assert_eq!(
        classify_origin(
            "https://app.agentscm.ai",
            Some("https://app.agentscm.ai"),
            &["https://app.agentscm.ai".to_owned()]
        ),
        OriginTrust::TrustedFirstParty
    );
    assert_eq!(
        classify_origin(
            "https://mdm.corp.example",
            mdm,
            &["https://mdm.corp.example".to_owned()]
        ),
        OriginTrust::TrustedMdm
    );
}

#[test]
fn mdm_plist_reader_parses_xml_respects_precedence_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed.plist");
    let fallback = dir.path().join("fallback.plist");

    let fallback_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <!-- comment with <key>HubURL</key><string>https://comment.example</string> -->
    <key>Nested</key>
    <dict>
        <key>HubURL</key>
        <string>https://nested-spoof.example</string>
    </dict>
    <key>HubURL</key>
    <string>https://Fallback.Corp.Example:443/</string>
</dict>
</plist>"#;
    std::fs::write(&fallback, fallback_xml).unwrap();

    // Missing managed plist -> uses fallback plist and ignores nested/commented keys.
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]).as_deref(),
        Some("https://fallback.corp.example")
    );

    // Valid managed plist WITHOUT HubURL -> falls through to fallback plist.
    let managed_without_key = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>OtherSetting</key>
    <true/>
</dict>
</plist>"#;
    std::fs::write(&managed, managed_without_key).unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]).as_deref(),
        Some("https://fallback.corp.example")
    );

    // Managed plist present with HubURL -> takes precedence over fallback.
    let managed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>HubURL</key>
    <string>https://managed.corp.example:8443</string>
</dict>
</plist>"#;
    std::fs::write(&managed, managed_xml).unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]).as_deref(),
        Some("https://managed.corp.example:8443")
    );

    // Invalid HubURL in higher-priority managed plist -> fails closed (None), does not fall through.
    let invalid_managed_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>HubURL</key>
    <string>http://insecure.corp.example</string>
</dict>
</plist>"#;
    std::fs::write(&managed, invalid_managed_xml).unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]),
        None
    );

    // Non-string HubURL in managed plist -> fails closed (None), does not fall through.
    let non_string_xml = r#"<plist version="1.0"><dict><key>HubURL</key><true/><key>Other</key><string>https://other.example</string></dict></plist>"#;
    std::fs::write(&managed, non_string_xml).unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]),
        None
    );
    assert_eq!(parse_xml_plist_string_key(non_string_xml, "HubURL"), None);

    // Malformed XML in managed plist -> fails closed (None), does not fall through.
    std::fs::write(&managed, "<plist version=\"1.0\"><dict><key>HubURL").unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]),
        None
    );

    // Corrupt binary plist in managed plist -> fails closed (None), does not fall through.
    std::fs::write(&managed, b"bplist00corrupt-binary-payload").unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]),
        None
    );

    // Oversized managed plist -> fails closed (None), does not fall through.
    std::fs::write(&managed, vec![b' '; (MAX_PLIST_BYTES as usize) + 16]).unwrap();
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed.as_path(), fallback.as_path()]),
        None
    );

    // Only nested HubURL -> returns None.
    let nested_only_xml = r#"<plist version="1.0"><dict><key>Sub</key><dict><key>HubURL</key><string>https://nested.example</string></dict></dict></plist>"#;
    assert_eq!(parse_xml_plist_string_key(nested_only_xml, "HubURL"), None);

    // CDATA inside <string> and outside <string> is handled safely.
    let cdata_xml = r#"<plist version="1.0"><dict><key>Note</key><string><![CDATA[ignored <key>HubURL</key>]]></string><key>HubURL</key><string><![CDATA[https://cdata.corp.example]]></string></dict></plist>"#;
    assert_eq!(
        parse_xml_plist_string_key(cdata_xml, "HubURL").as_deref(),
        Some("https://cdata.corp.example")
    );
}

#[cfg(unix)]
#[test]
fn mdm_plist_reader_fails_closed_on_symlink_managed_plist() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.plist");
    let managed_link = dir.path().join("managed.plist");
    let fallback = dir.path().join("fallback.plist");

    let valid_xml = r#"<plist version="1.0"><dict><key>HubURL</key><string>https://fallback.corp.example</string></dict></plist>"#;
    std::fs::write(&target, valid_xml).unwrap();
    std::fs::write(&fallback, valid_xml).unwrap();
    symlink(&target, &managed_link).unwrap();

    // Symlink at higher-priority path must fail closed rather than following or falling through.
    assert_eq!(
        read_mdm_hub_url_from_paths(&[managed_link.as_path(), fallback.as_path()]),
        None
    );
}

#[test]
fn mdm_plist_reader_supports_binary_plist_with_date_and_data_via_plutil() {
    if std::env::consts::OS != "macos" {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plist_path = dir.path().join("binary.plist");
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
    <key>EnrolledAt</key>
    <date>2026-12-16T18:00:00Z</date>
    <key>PayloadCert</key>
    <data>YWJjMTIz</data>
    <key>HubURL</key>
    <string>https://binary-mdm.corp.example</string>
</dict>
</plist>"#;
    std::fs::write(&plist_path, xml).unwrap();
    let status = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "binary1"])
        .arg(&plist_path)
        .status()
        .unwrap();
    assert!(status.success(), "plutil conversion failed");
    assert!(std::fs::read(&plist_path).unwrap().starts_with(b"bplist00"));

    assert_eq!(
        read_mdm_hub_url_from_paths(&[plist_path.as_path()]).as_deref(),
        Some("https://binary-mdm.corp.example")
    );
}

#[test]
fn known_origins_reads_sessions_and_connections_and_evaluate_gates_unknown_origins() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("agentscm");
    std::fs::create_dir_all(&cfg).unwrap();

    std::fs::write(
        cfg.join("hub-sessions.json"),
        serde_json::json!({
            "version": 2,
            "default_hub": "https://session-hub.example",
            "sessions": [
                {"hub": "https://SESSION-HUB.EXAMPLE:443/", "session": "secret-session-value"},
                {"hub": "http://invalid-remote.example", "session": "ignored"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        cfg.join("connections.json"),
        serde_json::json!({
            "version": 1,
            "connections": [
                {"hub": "https://conn-hub.example/"}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let known = known_origins_in(dir.path());
    assert_eq!(
        known,
        vec![
            "https://conn-hub.example".to_owned(),
            "https://session-hub.example".to_owned(),
        ]
    );

    // Known session origin -> Ready without confirmation.
    let known_outcome = evaluate_connect_uri_with(
        "agentscm://connect?hub=https://session-hub.example",
        None,
        &known,
        false,
    )
    .unwrap();
    assert_eq!(known_outcome.trust, OriginTrust::TrustedKnownSession);
    assert_eq!(known_outcome.status, ConnectUriStatus::Ready);

    // Unknown third-party origin without confirm -> ConfirmationRequired.
    let unconfirmed = evaluate_connect_uri_with(
        "agentscm://connect?hub=https://third-party.example",
        None,
        &known,
        false,
    )
    .unwrap();
    assert_eq!(unconfirmed.trust, OriginTrust::RequiresConfirmation);
    assert_eq!(unconfirmed.status, ConnectUriStatus::ConfirmationRequired);

    // Unknown third-party origin with confirm -> Ready (trust still accurately RequiresConfirmation).
    let confirmed = evaluate_connect_uri_with(
        "agentscm://connect?hub=https://third-party.example",
        None,
        &known,
        true,
    )
    .unwrap();
    assert_eq!(confirmed.trust, OriginTrust::RequiresConfirmation);
    assert_eq!(confirmed.status, ConnectUriStatus::Ready);
}
