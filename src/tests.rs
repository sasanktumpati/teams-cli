use crate::identity;
use crate::ingest::render;
use crate::live::{cookies, fetch, local_onedrive};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const ADA: &str = "8:orgid:cccccccc-3333-3333-3333-333333333333";

#[test]
fn test_identity_helpers() {
    assert!(identity::same_person(
        Some("8:orgid:AAAA-1111"),
        Some("8:orgid:aaaa-1111")
    ));
    assert_eq!(
        identity::one_on_one_oids("19:AAAA_BBBB@unq.gbl.spaces"),
        vec!["aaaa", "bbbb"]
    );
    assert_eq!(
        identity::clean_id(&json!(1795219003436.0)),
        Some("1795219003436".to_string())
    );
    assert_eq!(
        identity::clean_id(&json!("1795219003436.0")),
        Some("1795219003436".to_string())
    );
}

#[test]
fn test_render_html_events_and_reactions() {
    let html = r#"<blockquote itemtype="http://schema.skype.com/Reply"><strong>Bob</strong><p>build green?</p></blockquote><p>yes</p>"#;
    assert_eq!(render::html_to_text(html, &HashMap::new()), "> Bob: build green?\nyes");

    let mut mentions = HashMap::new();
    mentions.insert("0".into(), ADA.into());
    mentions.insert("1".into(), ADA.into());
    let mhtml = r#"<p>Hi <span itemtype="http://schema.skype.com/Mention" itemid="0">Ada</span> <span itemtype="http://schema.skype.com/Mention" itemid="1">Lovelace</span>!</p>"#;
    assert_eq!(render::html_to_text(mhtml, &mentions), "Hi @Ada Lovelace!");

    assert_eq!(render::reaction_emoji("like"), "\u{1f44d}");
    assert_eq!(render::reaction_emoji("1f680_rocket"), "🚀");

    let ev = render::render_event(
        "ThreadActivity/AddMember",
        "<addmember><initiator>8:orgid:a</initiator><target>8:orgid:b</target></addmember>",
        &|m| if m.ends_with(":a") { "Ada".into() } else { "Bob".into() },
    );
    assert_eq!(ev.as_deref(), Some("Ada added Bob"));
}

#[test]
fn test_cookies_sharepoint_siblings_and_onedrive() {
    let _g = ENV_LOCK.lock().unwrap();
    let td = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("TEAMS_CLI_HOME", td.path());
        std::env::set_var("TEAMS_CLI_ONEDRIVE_DIR", td.path().join("od"));
    }

    let pw = "test-safe-storage-secret";
    let key = cookies::derive_aes_key(pw);
    let key_v11 = cookies::derive_v11_aes_key(pw);
    assert_ne!(key, key_v11);
    let enc = cookies::encrypt_cookie_value("secret-token-123", ".asm.skype.com", pw, 24);
    assert_eq!(
        cookies::decrypt_cookie_value(&enc, ".asm.skype.com", &key, 24, "").unwrap(),
        "secret-token-123"
    );
    assert!(cookies::decrypt_cookie_value(&enc, ".sharepoint.com", &key, 24, "").is_err());
    assert!(cookies::decrypt_cookie_value(&enc, ".asm.skype.com", &key_v11, 24, "").is_err());

    let enc_v11 = cookies::encrypt_cookie_value_v11("secret-v11-token", ".asm.skype.com", pw, 24);
    assert!(enc_v11.starts_with(b"v11"));
    assert_eq!(
        cookies::decrypt_cookie_value(&enc_v11, ".asm.skype.com", &key_v11, 24, "").unwrap(),
        "secret-v11-token"
    );
    assert!(cookies::decrypt_cookie_value(&enc_v11, ".sharepoint.com", &key_v11, 24, "").is_err());
    assert!(cookies::decrypt_cookie_value(&enc_v11, ".asm.skype.com", &key, 24, "").is_err());

    let cks = vec![
        cookies::Cookie {
            host_key: ".asm.skype.com".into(),
            name: "skypetoken_asm".into(),
            value: "TOK".into(),
            path: "/".into(),
            expires_utc: 0,
            partitioned: false,
        },
        cookies::Cookie {
            host_key: ".evil.com".into(),
            name: "x".into(),
            value: "BAD".into(),
            path: "/".into(),
            expires_utc: 0,
            partitioned: false,
        },
    ];
    assert_eq!(
        cookies::build_cookie_header(&cks, "https://us-api.asm.skype.com/v1/x", None),
        "skypetoken_asm=TOK"
    );
    assert_eq!(
        cookies::build_cookie_header(&cks, "http://us-api.asm.skype.com/v1/x", None),
        ""
    );
    assert_eq!(cookies::build_cookie_header(&cks, "https://evil.com/steal", None), "");

    assert_eq!(
        cookies::sharepoint_sibling_host("contoso-my.sharepoint.com").as_deref(),
        Some("contoso.sharepoint.com")
    );
    assert_eq!(
        cookies::sharepoint_sibling_host("contoso.sharepoint.com").as_deref(),
        Some("contoso-my.sharepoint.com")
    );
    assert_eq!(
        cookies::sharepoint_sibling_host(".CONTOSO.sharepoint.com.").as_deref(),
        Some("contoso-my.sharepoint.com")
    );
    assert_eq!(cookies::sharepoint_sibling_host("contoso-admin.sharepoint.com"), None);
    assert_eq!(
        cookies::sharepoint_sibling_host("contoso-admin-my.sharepoint.com"),
        None
    );
    assert_eq!(cookies::sharepoint_sibling_host("contoso-my-my.sharepoint.com"), None);
    assert_eq!(cookies::sharepoint_sibling_host("sub.contoso.sharepoint.com"), None);
    assert_eq!(cookies::sharepoint_sibling_host("sharepoint.com"), None);
    assert_eq!(cookies::sharepoint_sibling_host("-my.sharepoint.com"), None);
    assert_eq!(cookies::sharepoint_sibling_host("evil.com"), None);

    let sp_cks = vec![
        cookies::Cookie {
            host_key: "contoso-my.sharepoint.com".into(),
            name: "SPOIDCRL".into(),
            value: "MY_SPO".into(),
            path: "/".into(),
            expires_utc: 0,
            partitioned: true,
        },
        cookies::Cookie {
            host_key: "contoso-my.sharepoint.com".into(),
            name: "FedAuth".into(),
            value: "MY_FED".into(),
            path: "/".into(),
            expires_utc: 0,
            partitioned: false,
        },
        cookies::Cookie {
            host_key: "contoso.sharepoint.com".into(),
            name: "MSFPC".into(),
            value: "TEAM_FPC".into(),
            path: "/".into(),
            expires_utc: 0,
            partitioned: true,
        },
    ];
    assert_eq!(
        cookies::build_cookie_header(&sp_cks, "https://contoso.sharepoint.com/sites/Eng/file.zip", None),
        "MSFPC=TEAM_FPC; SPOIDCRL=MY_SPO"
    );
    assert_eq!(
        cookies::build_cookie_header(&sp_cks, "https://other.sharepoint.com/sites/Eng/file.zip", None),
        ""
    );
    assert_eq!(
        cookies::build_cookie_header(&sp_cks, "https://contoso-admin.sharepoint.com/", None),
        ""
    );

    let mut sp_direct = sp_cks.clone();
    sp_direct.push(cookies::Cookie {
        host_key: "contoso.sharepoint.com".into(),
        name: "SPOIDCRL".into(),
        value: "TEAM_SPO".into(),
        path: "/".into(),
        expires_utc: 0,
        partitioned: true,
    });
    assert_eq!(
        cookies::build_cookie_header(&sp_direct, "https://contoso.sharepoint.com/sites/Eng/file.zip", None),
        "MSFPC=TEAM_FPC; SPOIDCRL=TEAM_SPO"
    );

    let mut sp_empty_direct = sp_cks;
    sp_empty_direct.push(cookies::Cookie {
        host_key: "contoso.sharepoint.com".into(),
        name: "SPOIDCRL".into(),
        value: String::new(),
        path: "/".into(),
        expires_utc: 0,
        partitioned: false,
    });
    assert_eq!(
        cookies::build_cookie_header(
            &sp_empty_direct,
            "https://contoso.sharepoint.com/sites/Eng/file.zip",
            None
        ),
        "MSFPC=TEAM_FPC; SPOIDCRL=MY_SPO"
    );

    assert_eq!(
        fetch::rewrite_download_url("https://contoso.sharepoint.com/:x:/g/personal/doc"),
        "https://contoso.sharepoint.com/:x:/g/personal/doc?download=1"
    );

    let od = td.path().join("od");
    std::fs::create_dir_all(&od).unwrap();
    std::fs::write(od.join("Plan.pdf"), b"pdf").unwrap();
    assert!(local_onedrive::find_onedrive_file("Plan.pdf", None).is_some());
    assert!(local_onedrive::find_onedrive_file("../Plan.pdf", None).is_none());
    assert!(local_onedrive::find_onedrive_file("/etc/passwd", None).is_none());
}
