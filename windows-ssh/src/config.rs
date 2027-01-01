//! Server profiles, app settings and `ssh://` links.

use base64::{
    Engine,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig},
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// One SSH server. Only direct connections exist in this app.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    /// OpenSSH private key text; used instead of the password when set.
    pub private_key: String,
    /// Port of badvpn-udpgw on the server's loopback; 0 means none.
    pub udpgw_port: u16,
    /// The server identity the user trusted, as an OpenSSH public key.
    pub host_key: Option<String>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile").field("name", &self.name).field("uses_key", &self.uses_key()).finish_non_exhaustive()
    }
}

impl Profile {
    pub fn uses_key(&self) -> bool {
        !self.private_key.trim().is_empty()
    }

    /// Checks the fields and brings the private key into its exact form.
    pub fn validate(&mut self) -> Result<(), String> {
        for text in [&mut self.name, &mut self.host, &mut self.user] {
            *text = text.trim().to_owned();
        }
        if self.host.is_empty() || self.host.contains(char::is_whitespace) {
            return Err("Enter the server address.".into());
        }
        if self.port == 0 {
            return Err("The port must be between 1 and 65535.".into());
        }
        if self.user.is_empty() {
            return Err("Enter the user name.".into());
        }
        if self.uses_key() {
            self.private_key = normalize_key(&self.private_key)?;
        } else if self.password.is_empty() {
            return Err("Enter a password or a private key.".into());
        }
        if self.name.is_empty() {
            self.name = format!("{}@{}", self.user, self.host);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Keep the internet blocked while a dropped connection is restored.
    pub kill_switch: bool,
    /// Send traffic for Iranian addresses outside the tunnel.
    pub iran_direct: bool,
    /// Full paths of programs that stay outside the tunnel.
    pub direct_apps: Vec<String>,
    /// Connect as soon as the app starts.
    pub connect_on_start: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { kill_switch: true, iran_direct: false, direct_apps: Vec::new(), connect_on_start: false }
    }
}

/// Everything the app stores.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub profiles: Vec<Profile>,
    pub selected: usize,
    pub settings: Settings,
}

/// Cleans up a pasted private key: line endings, indentation, blank lines.
pub fn normalize_key(text: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let first = lines.first().copied().unwrap_or_default();
    if first.starts_with("ssh-") || first.starts_with("ecdsa-") {
        return Err("This is the public key. Paste the private key instead.".into());
    }
    if !(first.starts_with("-----BEGIN ") && first.ends_with("-----")) {
        return Err("The first line of the private key is missing. Copy it again from \
                    \"-----BEGIN\" to \"-----END\", including both lines."
            .into());
    }
    let last = lines.last().copied().unwrap_or_default();
    if !(last.starts_with("-----END ") && last.ends_with("-----")) {
        return Err("The last line of the private key is missing. Copy it again from \
                    \"-----BEGIN\" to \"-----END\", including both lines."
            .into());
    }
    Ok(lines.join("\n") + "\n")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .filter(|_| bytes[i] == b'%')
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(byte) = hex {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

fn decode_base64(text: &str) -> Option<String> {
    let engine = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let standard = text.replace('-', "+").replace('_', "/");
    String::from_utf8(engine.decode(standard).ok()?).ok()
}

/// Reads the `ssh://` link that Hesam Void shares.
pub fn parse_link(link: &str) -> Result<Profile, String> {
    const BAD: &str = "This is not a valid ssh:// link.";
    let link = link.trim();
    let rest = link.get(..6).filter(|scheme| scheme.eq_ignore_ascii_case("ssh://")).map(|_| &link[6..]).ok_or(BAD)?;
    let (rest, name) = rest.split_once('#').unwrap_or((rest, ""));
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (login, server) = rest.trim_end_matches('/').rsplit_once('@').ok_or(BAD)?;
    let (user, password) = login.split_once(':').unwrap_or((login, ""));
    let (host, port) = match server.strip_prefix('[') {
        Some(v6) => {
            let (host, tail) = v6.split_once(']').ok_or(BAD)?;
            (host, tail.strip_prefix(':').unwrap_or("22"))
        }
        None => server.rsplit_once(':').unwrap_or((server, "22")),
    };

    let mut profile = Profile {
        name: percent_decode(name),
        host: host.to_owned(),
        port: port.parse().map_err(|_| BAD)?,
        user: percent_decode(user),
        password: percent_decode(password),
        ..Default::default()
    };
    for (key, value) in query.split('&').filter_map(|part| part.split_once('=')) {
        let value = percent_decode(&value.replace('+', " "));
        let unsupported = match key {
            "type" => !value.is_empty() && !value.eq_ignore_ascii_case("direct"),
            "payload" | "proxy" => !value.trim().is_empty(),
            "keypass" if !value.is_empty() => {
                return Err("Private keys with a passphrase are not supported.".into());
            }
            _ => false,
        };
        if unsupported {
            return Err("Only Direct SSH servers work in this app.".into());
        }
        match key {
            "udpgw" => profile.udpgw_port = value.parse().unwrap_or(0),
            "key" => profile.private_key = decode_base64(&value).ok_or(BAD)?,
            _ => {}
        }
    }
    profile.validate()?;
    Ok(profile)
}
