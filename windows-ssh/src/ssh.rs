//! The SSH connection: modern algorithms only, and a pinned server identity.

use crate::{config::Profile, platform::Platform};
use russh::{
    Channel, ChannelStream, Disconnect, Preferred, cipher,
    client::{self, AuthResult, KeyboardInteractiveAuthResponse, Msg},
    compression, kex,
    keys::{Algorithm, EcdsaCurve, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate},
    mac,
};
use std::{
    borrow::Cow,
    fmt, io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpSocket, sync::watch, time::timeout};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(25);
const OPEN_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone, Debug, PartialEq)]
pub enum SshError {
    Network(String),
    /// First contact: nothing was sent yet, the user has to decide.
    UnknownServer {
        key: String,
        fingerprint: String,
    },
    /// The server is not the one the user trusted.
    ServerChanged,
    PrivateKey(String),
    SignIn {
        with_key: bool,
    },
    Incompatible(String),
}

impl fmt::Display for SshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(why) => write!(f, "The server cannot be reached: {why}"),
            Self::UnknownServer { .. } => f.write_str("The server is not trusted yet."),
            Self::ServerChanged => f.write_str(
                "The server's identity has changed, so nothing was sent to it. If you reinstalled the \
                 server, choose Edit > Forget. If not, someone may be intercepting you.",
            ),
            Self::PrivateKey(why) => write!(f, "The private key cannot be used: {why}"),
            Self::SignIn { with_key: true } => f.write_str("The server did not accept this user name and private key."),
            Self::SignIn { with_key: false } => f.write_str("The server did not accept this user name and password."),
            Self::Incompatible(why) => {
                write!(f, "The server offers no secure method this app accepts: {why}")
            }
        }
    }
}

struct Client {
    trusted: Option<PublicKey>,
    refused: Arc<Mutex<Option<SshError>>>,
    /// Closes together with the connection.
    _alive: watch::Sender<()>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let error = match &self.trusted {
            Some(trusted) if trusted.key_data() == key.key_data() => return Ok(true),
            Some(_) => SshError::ServerChanged,
            None => {
                SshError::UnknownServer { key: key.to_openssh().map_err(|_| russh::Error::UnknownKey)?, fingerprint }
            }
        };
        *self.refused.lock().unwrap() = Some(error);
        Ok(false)
    }
}

fn preferred(trusted: Option<&PublicKey>) -> Preferred {
    let keys = match trusted {
        // Ask for the kind of key that was trusted, so a server with several
        // keys does not look like a different one.
        Some(key) => vec![key.algorithm()],
        None => vec![
            Algorithm::Ed25519,
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 },
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP384 },
            Algorithm::Ecdsa { curve: EcdsaCurve::NistP521 },
        ],
    };
    Preferred {
        kex: Cow::Borrowed(&[
            kex::MLKEM768X25519_SHA256,
            kex::SNTRUP761X25519_SHA512,
            kex::SNTRUP761X25519_SHA512_OPENSSH,
            kex::CURVE25519,
            kex::CURVE25519_PRE_RFC_8731,
            kex::EXTENSION_SUPPORT_AS_CLIENT,
            kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
        ]),
        key: Cow::Owned(keys),
        host_key_certificates: Cow::Borrowed(&[]),
        cipher: Cow::Borrowed(&[cipher::AES_128_GCM, cipher::AES_256_GCM, cipher::CHACHA20_POLY1305]),
        mac: Cow::Borrowed(&[mac::HMAC_SHA256_ETM, mac::HMAC_SHA512_ETM]),
        compression: Cow::Borrowed(&[compression::NONE]),
    }
}

pub struct SshLink {
    handle: client::Handle<Client>,
    alive: watch::Receiver<()>,
}

pub type Stream = ChannelStream<Msg>;

impl SshLink {
    pub async fn connect(profile: &Profile, server: SocketAddr, platform: &dyn Platform) -> Result<Self, SshError> {
        let trusted = match &profile.host_key {
            Some(text) => Some(
                PublicKey::from_openssh(text)
                    .map_err(|_| SshError::Incompatible("the saved server identity is damaged".into()))?,
            ),
            None => None,
        };
        let private_key = match profile.uses_key() {
            true => Some(read_private_key(&profile.private_key)?),
            false => None,
        };

        let socket = timeout(CONNECT_TIMEOUT, connect_outside(server, platform))
            .await
            .map_err(|_| SshError::Network("no answer".into()))?
            .map_err(|e| SshError::Network(describe(&e)))?;

        let mut config = client::Config::default();
        config.client_id = russh::SshId::Standard("SSH-2.0-OpenSSH_9.9".into());
        config.preferred = preferred(trusted.as_ref());
        config.window_size = 8 * 1024 * 1024;
        config.channel_buffer_size = 1024;
        config.max_channels = 8192;
        config.keepalive_interval = Some(Duration::from_secs(10));
        config.keepalive_max = 3;
        config.nodelay = true;
        let refused = Arc::new(Mutex::new(None));
        let (alive_tx, alive) = watch::channel(());
        let client = Client { trusted, refused: refused.clone(), _alive: alive_tx };
        let login = async {
            let mut handle = client::connect_stream(Arc::new(config), socket, client).await?;
            let accepted = match private_key {
                Some(key) => {
                    handle.authenticate_publickey(&profile.user, PrivateKeyWithHashAlg::new(key, None)).await?.success()
                }
                None => sign_in_with_password(&mut handle, profile).await?,
            };
            Ok::<_, russh::Error>((handle, accepted))
        };
        let result = timeout(LOGIN_TIMEOUT, login).await;
        if let Some(error) = refused.lock().unwrap().take() {
            return Err(error);
        }
        match result {
            Err(_) => Err(SshError::Network("the server stopped answering while signing in".into())),
            Ok(Err(russh::Error::NoCommonAlgo { kind, .. })) => Err(SshError::Incompatible(format!("{kind:?}"))),
            Ok(Err(error)) => Err(SshError::Network(error.to_string())),
            Ok(Ok((_, false))) => Err(SshError::SignIn { with_key: profile.uses_key() }),
            Ok(Ok((handle, true))) => Ok(Self { handle, alive }),
        }
    }

    /// Opens a TCP connection from the server to `host:port`.
    pub async fn open(&self, host: IpAddr, port: u16) -> io::Result<Stream> {
        let open = self.handle.channel_open_direct_tcpip(host.to_string(), port.into(), "127.0.0.1", 0);
        let channel: Channel<Msg> =
            timeout(OPEN_TIMEOUT, open).await.map_err(|_| io::ErrorKind::TimedOut)?.map_err(io::Error::other)?;
        Ok(channel.into_stream())
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Returns when the connection is gone.
    pub async fn closed(&self) {
        let mut alive = self.alive.clone();
        while alive.changed().await.is_ok() {}
    }

    /// Whether the server answers right now.
    pub async fn answers(&self) -> bool {
        matches!(timeout(Duration::from_secs(5), self.handle.send_ping()).await, Ok(Ok(())))
    }

    pub async fn disconnect(&self) {
        let bye = self.handle.disconnect(Disconnect::ByApplication, "", "");
        let _ = timeout(Duration::from_secs(1), bye).await;
    }
}

/// Connects a TCP socket over the real network.
pub async fn connect_outside(to: SocketAddr, platform: &dyn Platform) -> io::Result<tokio::net::TcpStream> {
    let socket = match to {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    if let IpAddr::V4(ip) = to.ip() {
        platform.bind_outside((&socket).into(), ip)?;
    }
    let stream = socket.connect(to).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

fn read_private_key(text: &str) -> Result<Arc<russh::keys::PrivateKey>, SshError> {
    let text = crate::config::normalize_key(text).map_err(SshError::PrivateKey)?;
    let key = russh::keys::PrivateKey::from_openssh(&text)
        .map_err(|_| SshError::PrivateKey("it must be an Ed25519 or ECDSA key in OpenSSH format.".into()))?;
    if key.is_encrypted() {
        return Err(SshError::PrivateKey("it is protected with a passphrase.".into()));
    }
    Ok(Arc::new(key))
}

async fn sign_in_with_password(handle: &mut client::Handle<Client>, profile: &Profile) -> Result<bool, russh::Error> {
    match handle.authenticate_password(&profile.user, &profile.password).await? {
        AuthResult::Success => return Ok(true),
        AuthResult::Failure { remaining_methods, .. }
            if remaining_methods.contains(&russh::MethodKind::KeyboardInteractive) => {}
        AuthResult::Failure { .. } => return Ok(false),
    }
    // Some servers only ask for the password interactively.
    let mut answer = handle.authenticate_keyboard_interactive_start(&profile.user, None).await?;
    for _ in 0..3 {
        let prompts = match answer {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => prompts,
        };
        let replies = prompts.iter().map(|_| profile.password.clone()).collect();
        answer = handle.authenticate_keyboard_interactive_respond(replies).await?;
    }
    Ok(matches!(answer, KeyboardInteractiveAuthResponse::Success))
}

fn describe(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::ConnectionRefused => "the port is closed".into(),
        io::ErrorKind::TimedOut => "no answer".into(),
        io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable => "no internet connection".into(),
        _ => error.to_string(),
    }
}
