//! DNS message helpers and the resolver that runs inside the tunnel.

const HEADER: usize = 12;

/// End of the first question and its type.
fn question(message: &[u8]) -> Option<(usize, u16)> {
    if message.len() < HEADER || message[4..6] != [0, 1] {
        return None;
    }
    let mut at = HEADER;
    loop {
        let len = usize::from(*message.get(at)?);
        at += 1;
        if len == 0 {
            break;
        }
        if len > 63 {
            return None;
        }
        at += len;
    }
    let kind = message.get(at..at + 2)?;
    message.get(at + 2..at + 4)?;
    Some((at + 4, u16::from_be_bytes([kind[0], kind[1]])))
}

/// The tunnel carries IPv4 only, so IPv6 lookups are answered locally.
pub fn is_ipv6_question(query: &[u8]) -> bool {
    matches!(question(query), Some((_, 28)))
}

fn reply(query: &[u8], flags: u8, code: u8) -> Option<Vec<u8>> {
    let (end, _) = question(query)?;
    let mut out = query[..end].to_vec();
    out[2] = 0x80 | (query[2] & 0x79) | flags;
    out[3] = 0x80 | code;
    out[6..HEADER].fill(0);
    Some(out)
}

/// "The name exists, but has no such record."
pub fn empty_answer(query: &[u8]) -> Option<Vec<u8>> {
    reply(query, 0, 0)
}

pub fn servfail(query: &[u8]) -> Option<Vec<u8>> {
    reply(query, 0, 2)
}

/// Largest UDP answer the client accepts (EDNS, RFC 6891).
fn udp_limit(query: &[u8]) -> usize {
    let announced = question(query).and_then(|(end, _)| {
        let opt = query.get(end..end + 5)?;
        (query[10..12] != [0, 0] && opt[..3] == [0, 0, 41]).then(|| usize::from(u16::from_be_bytes([opt[3], opt[4]])))
    });
    announced.unwrap_or(512).clamp(512, 4096)
}

/// Replaces an answer too large for UDP by one that asks for TCP.
pub fn fit_udp(query: &[u8], answer: Vec<u8>) -> Vec<u8> {
    if answer.len() <= udp_limit(query) {
        return answer;
    }
    reply(query, 2, 0).unwrap_or(answer)
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

use crate::ssh::{SshLink, Stream};
use std::{collections::HashMap, io, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot, watch},
    time::timeout,
};

pub const UPSTREAMS: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)];

type Request = (Vec<u8>, oneshot::Sender<Vec<u8>>);

/// Answers DNS queries over one shared TCP connection that the SSH server
/// makes for us, so lookups never leave the tunnel.
pub struct Resolver {
    links: watch::Receiver<Option<Arc<SshLink>>>,
    connection: Mutex<(usize, Option<mpsc::Sender<Request>>)>,
}

impl Resolver {
    pub fn new(links: watch::Receiver<Option<Arc<SshLink>>>) -> Self {
        Self { links, connection: Mutex::new((0, None)) }
    }

    /// The answer to send back to the program, whatever happens.
    pub async fn answer(&self, query: &[u8]) -> Option<Vec<u8>> {
        if is_ipv6_question(query) {
            return empty_answer(query);
        }
        question(query)?;
        for _ in 0..3 {
            if let Some(answer) = self.ask(query).await {
                return Some(answer);
            }
        }
        servfail(query)
    }

    async fn ask(&self, query: &[u8]) -> Option<Vec<u8>> {
        let requests = self.requests().await?;
        let (reply, answer) = oneshot::channel();
        let asked = requests.send((query.to_vec(), reply)).await.is_ok();
        match timeout(Duration::from_secs(4), answer).await {
            Ok(Ok(answer)) if asked => Some(answer),
            failure => {
                let mut connection = self.connection.lock().await;
                let same = connection.1.as_ref().is_some_and(|c| c.same_channel(&requests));
                if same {
                    connection.1 = None;
                    // Silence means the upstream is the problem; a closed
                    // connection is only its normal idle timeout.
                    connection.0 += usize::from(failure.is_err());
                }
                None
            }
        }
    }

    async fn requests(&self) -> Option<mpsc::Sender<Request>> {
        let mut connection = self.connection.lock().await;
        if let Some(requests) = connection.1.as_ref().filter(|c| !c.is_closed()) {
            return Some(requests.clone());
        }
        let link = current_link(&self.links, Duration::from_secs(4)).await?;
        let upstream = UPSTREAMS[connection.0 % UPSTREAMS.len()];
        match link.open(upstream.into(), 53).await {
            Ok(stream) => {
                let (tx, rx) = mpsc::channel(256);
                tokio::spawn(serve(stream, rx));
                connection.1 = Some(tx.clone());
                Some(tx)
            }
            Err(_) => {
                connection.0 += 1;
                None
            }
        }
    }
}

/// The live connection, waiting a moment if it is being restored.
pub async fn current_link(links: &watch::Receiver<Option<Arc<SshLink>>>, patience: Duration) -> Option<Arc<SshLink>> {
    let mut links = links.clone();
    let link = timeout(patience, links.wait_for(Option::is_some)).await.ok()?.ok()?;
    link.clone()
}

async fn serve(stream: Stream, mut requests: mpsc::Receiver<Request>) -> io::Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    let (answers_tx, mut answers) = mpsc::channel::<Vec<u8>>(64);
    let reader = async move {
        loop {
            let length = read.read_u16().await?;
            let mut answer = vec![0; length.into()];
            read.read_exact(&mut answer).await?;
            if answers_tx.send(answer).await.is_err() {
                return Ok::<_, io::Error>(());
            }
        }
    };
    let writer = async move {
        let mut waiting: HashMap<u16, (u16, oneshot::Sender<Vec<u8>>)> = HashMap::new();
        let mut next = 0u16;
        loop {
            tokio::select! {
                Some((mut query, reply)) = requests.recv() => {
                    waiting.retain(|_, (_, reply)| !reply.is_closed());
                    while waiting.contains_key(&next) {
                        next = next.wrapping_add(1);
                    }
                    let id = u16::from_be_bytes([query[0], query[1]]);
                    query[..2].copy_from_slice(&next.to_be_bytes());
                    waiting.insert(next, (id, reply));
                    next = next.wrapping_add(1);
                    let mut frame = (query.len() as u16).to_be_bytes().to_vec();
                    frame.append(&mut query);
                    write.write_all(&frame).await?;
                    write.flush().await?;
                }
                Some(mut answer) = answers.recv() => {
                    if answer.len() < HEADER {
                        continue;
                    }
                    let id = u16::from_be_bytes([answer[0], answer[1]]);
                    if let Some((original, reply)) = waiting.remove(&id) {
                        answer[..2].copy_from_slice(&original.to_be_bytes());
                        let _ = reply.send(answer);
                    }
                }
                else => return Ok::<_, io::Error>(()),
            }
        }
    };
    tokio::select! {
        done = reader => done,
        done = writer => done,
    }
}
