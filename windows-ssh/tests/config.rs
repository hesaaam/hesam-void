use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hvssh::config::{Profile, Settings, normalize_key, parse_link};

const KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\nBBBB\n-----END OPENSSH PRIVATE KEY-----\n";

#[test]
fn reads_a_password_link() {
    let p = parse_link("ssh://amir:p%40ss%3Aw@1.2.3.4:2222?type=direct&udpgw=0#My%20Server").unwrap();
    assert_eq!((p.host.as_str(), p.port, p.user.as_str()), ("1.2.3.4", 2222, "amir"));
    assert_eq!(p.password, "p@ss:w");
    assert_eq!(p.name, "My Server");
    assert_eq!(p.udpgw_port, 0);
}

#[test]
fn reads_a_private_key_link() {
    let link =
        format!("ssh://amir@host.example:22?type=direct&udpgw=7300&key={}#K", URL_SAFE_NO_PAD.encode(KEY.trim()));
    let p = parse_link(&link).unwrap();
    assert_eq!(p.private_key, KEY);
    assert_eq!(p.password, "");
    assert_eq!(p.udpgw_port, 7300);
}

#[test]
fn defaults_port_and_name() {
    let p = parse_link("ssh://amir:x@example.com").unwrap();
    assert_eq!(p.port, 22);
    assert_eq!(p.name, "amir@example.com");
}

#[test]
fn refuses_links_that_are_not_direct() {
    for link in [
        "ssh://a:b@h:443?type=tls&sni=x.com",
        "ssh://a:b@h:80?type=ws",
        "ssh://a:b@h:53?type=slowdns",
        "ssh://a:b@h:22?type=direct&payload=R0VU",
        "ssh://a:b@h:22?type=direct&proxy=1.1.1.1:80",
    ] {
        let error = parse_link(link).unwrap_err();
        assert!(error.contains("Direct"), "{link}: {error}");
    }
}

#[test]
fn refuses_broken_links() {
    for link in ["", "vless://x", "ssh://host:22", "ssh://a:b@:22", "ssh://a:b@h:0", "ssh://a:b@h:99999"] {
        assert!(parse_link(link).is_err(), "{link}");
    }
}

#[test]
fn key_text_from_windows_is_cleaned() {
    let pasted = format!("\r\n  {}  \r\n", KEY.trim().replace('\n', "\r\n"));
    assert_eq!(normalize_key(&pasted).unwrap(), KEY);
}

#[test]
fn key_without_begin_or_end_line_is_explained() {
    assert!(normalize_key("AAAA\nBBBB\n-----END OPENSSH PRIVATE KEY-----").unwrap_err().contains("BEGIN"));
    assert!(normalize_key("-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA").unwrap_err().contains("END"));
}

#[test]
fn a_public_key_is_not_accepted_as_private() {
    assert!(normalize_key("ssh-ed25519 AAAAC3Nz me").unwrap_err().contains("public"));
}

#[test]
fn profile_needs_a_way_to_sign_in() {
    let mut p = parse_link("ssh://amir:x@example.com").unwrap();
    assert!(p.validate().is_ok());
    p.password.clear();
    assert!(p.validate().unwrap_err().contains("password"));
}

#[test]
fn secrets_never_appear_in_debug_output() {
    let p = Profile { password: "hunter2".into(), private_key: KEY.into(), ..Default::default() };
    let text = format!("{p:?}");
    assert!(!text.contains("hunter2") && !text.contains("AAAA"), "{text}");
}

#[test]
fn safe_defaults() {
    let s: Settings = serde_json::from_str("{}").unwrap();
    assert!(s.kill_switch);
    assert!(!s.iran_direct);
    assert!(s.direct_apps.is_empty());
}
