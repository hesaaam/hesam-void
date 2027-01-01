//! A small SSH server for the Windows tests: any user, password `test`,
//! only TCP forwarding. Prints `OPEN host port` for every connection it
//! makes, which is how the tests know what went through the tunnel.

use russh::{
    Channel, ChannelId,
    keys::{Algorithm, PrivateKey},
    server::{self, Auth, ChannelOpenHandle, Msg, Session},
};
use std::{sync::Arc, time::Duration};

struct Forwarder;

impl server::Handler for Forwarder {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, russh::Error> {
        Ok(if password == "test" { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), russh::Error> {
        println!("OPEN {host} {port}");
        // Stands for this machine, so speed can be measured without the internet.
        let host = if host == "198.51.100.7" { "127.0.0.1" } else { host };
        let target = (host.to_owned(), port as u16);
        tokio::spawn(async move {
            if let Ok(mut server) = tokio::net::TcpStream::connect(target).await {
                reply.accept().await;
                let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut server).await;
            }
        });
        Ok(())
    }

    async fn channel_eof(&mut self, _: ChannelId, _: &mut Session) -> Result<(), russh::Error> {
        Ok(())
    }
}

/// `server port keyfile`; the key is created when the file is missing.
#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().unwrap().parse().unwrap();
    let file = args.next().unwrap();
    let key = match std::fs::read_to_string(&file) {
        Ok(text) => PrivateKey::from_openssh(text).unwrap(),
        Err(_) => {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            std::fs::write(&file, key.to_openssh(Default::default()).unwrap().as_bytes()).unwrap();
            key
        }
    };
    let mut config = server::Config::default();
    config.keys = vec![key];
    config.auth_rejection_time = Duration::ZERO;
    config.nodelay = true;
    let config = Arc::new(config);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    println!("READY");
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let config = config.clone();
        tokio::spawn(async move {
            if let Ok(session) = server::run_stream(config, stream, Forwarder).await {
                let _ = session.await;
            }
        });
    }
}
