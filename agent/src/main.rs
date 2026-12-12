//! monitor-agent: reports one Linux host to a monitor hub over WebSocket.

mod collect;

use std::time::Duration;

// Shares the clock `tokio::time::timeout` and `sleep` read, so deadline
// arithmetic cannot drift from the timers enforcing it, and tests can advance
// it. Outside a paused runtime this is the monotonic clock.
use tokio::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{Sink, SinkExt, StreamExt};
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use collect::Collector;

/// The generation this build belongs to, named for deep-space probes in launch
/// order -- pio (Pioneer), voy (Voyager), cas (Cassini), new (New Horizons), jun (Juno).
/// Reported to the hub in every hello and
/// shown to the operator, never compared programmatically; the Cargo package
/// version stays numeric because the toolchain requires semver.
pub const CODENAME: &str = "jun";

struct Args {
    server: String,
    token: String,
    interval: u64,
    /// Permits plain HTTP to a hub reached at ip:port with no TLS in front.
    /// Off by default: the token would otherwise travel in the clear.
    insecure: bool,
}

fn usage() -> ! {
    eprintln!(
        "monitor-agent {}\n\n\
         Usage: monitor-agent --server <url> --token <token> [options]\n\n\
         Options:\n  \
           --server <url>       Hub base URL, e.g. https://hub.example.com\n  \
           --token <token>      Node token from the hub panel\n  \
           --interval <secs>    Report interval (default 1)\n  \
           --insecure           Allow plain ws:// to a remote hub; the token\n  \
                                travels in the clear. Only for a hub reached\n  \
                                at ip:port with no TLS in front.\n",
        CODENAME
    );
    std::process::exit(2)
}

fn parse_args() -> Result<Args> {
    parse(std::env::args().skip(1))
}

/// The arguments after the program's own name.
fn parse<I: Iterator<Item = String>>(args: I) -> Result<Args> {
    let (mut server, mut token, mut interval, mut insecure) = (None, None, 1u64, false);
    let mut it = args;
    while let Some(arg) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| usage());
        match arg.as_str() {
            "--server" => server = Some(value()),
            "--token" => token = Some(value()),
            "--interval" => interval = value().parse().unwrap_or_else(|_| usage()),
            "--insecure" => insecure = true,
            "-h" | "--help" => usage(),
            // Never repeated in the message: the argument nobody recognised may
            // be the token itself, written as `--token=<token>`, and stderr is
            // the journal, which a restart loop rewrites every few seconds.
            _ => bail!(
                "unknown argument (not repeated here: it may hold the token). \
                 Each option takes its value as the next argument, e.g. --token <token>; see --help"
            ),
        }
    }
    let server = server.or_else(|| std::env::var("MONITOR_SERVER").ok()).unwrap_or_else(|| usage());
    let token = token.or_else(|| std::env::var("MONITOR_TOKEN").ok()).unwrap_or_else(|| usage());
    Ok(Args { server, token, interval: interval.clamp(1, 3600), insecure })
}

/// `https://host/path` -> `wss://host/path/api/agent/ws`. The token travels in
/// an Authorization header rather than the query string, keeping it out of
/// reverse-proxy access logs.
///
/// `insecure` declares that the hub has no TLS. It permits plain ws:// to a
/// remote hub and suppresses the bare-host upgrade to TLS; without the latter
/// the flag would dial a port that cannot complete a TLS handshake.
fn ws_url(server: &str, insecure: bool) -> Result<String> {
    let base = server.trim_end_matches('/');
    let scheme = if insecure { "ws" } else { "wss" };
    let base = match base.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("https") => format!("wss://{rest}"),
        Some((s, rest)) if s.eq_ignore_ascii_case("http") => format!("ws://{rest}"),
        Some((s, rest)) if s.eq_ignore_ascii_case("wss") => format!("wss://{rest}"),
        Some((s, rest)) if s.eq_ignore_ascii_case("ws") => format!("ws://{rest}"),
        _ => format!("{scheme}://{base}"),
    };
    // RFC 3986 places userinfo before the host, so `127.0.0.1:28080@evil.example.com`
    // reads as loopback to any check that splits at the first colon while the
    // connection goes to the name following it -- bypassing both the refusal below
    // and `--insecure`. A hub address never needs userinfo, so it is rejected.
    let authority = base.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    if authority.contains('@') {
        bail!("server URL must not contain '@': the host is whatever follows it, not what precedes it");
    }
    if base.starts_with("ws://") && !insecure && !is_loopback(&base) {
        bail!(
            "refusing plaintext ws:// to a remote hub; the token would travel in the clear. \
             Pass --insecure if that hub really has no TLS"
        );
    }
    Ok(format!("{base}/api/agent/ws"))
}

/// Parses the host rather than prefix-matching it: `127.attacker.example`
/// begins with the loopback net but resolves elsewhere. IPv6 literals are
/// bracketed, so the port is not split off at the first colon. Anything that is
/// not a literal loopback address falls to the plaintext refusal, including
/// `::ffff:127.0.0.1`.
///
/// `ws_url` has already rejected an authority containing `@`, so the first
/// colon here is the port separator.
fn is_loopback(url: &str) -> bool {
    let authority = url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    host.parse::<std::net::IpAddr>().map_or(host.eq_ignore_ascii_case("localhost"), |ip| ip.is_loopback())
}

#[derive(Deserialize)]
struct Rpc {
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Deserialize, Clone, Debug)]
struct PingTask {
    id: i64,
    target: String,
    interval: u64,
}

fn notify(method: &str, params: serde_json::Value) -> Message {
    Message::Text(
        serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string().into(),
    )
}

/// Writes under a deadline drawn from the remaining silence budget.
///
/// Reads and writes share one `select!` loop, so a socket that never drains
/// also stalls the watchdog; the kernel abandons such a socket only after
/// tcp_retries2, roughly fifteen minutes.
///
/// Charging the write against the remaining budget rather than a fresh
/// [`HUB_SILENCE`] bounds a stall at the end of a quiet stretch: two full
/// budgets would exceed the 120s after which the hub drops the node. An
/// exhausted budget fails the write and ends the session, as the watchdog
/// would have.
///
/// A timed-out write leaves a partial frame in the stream; every caller ends
/// the session on the error, discarding it with the socket.
async fn send(
    ws: &mut (impl Sink<Message, Error = WsError> + Unpin),
    m: Message,
    budget: Duration,
) -> Result<()> {
    tokio::time::timeout(budget, ws.send(m))
        .await
        .map_err(|_| anyhow!("write stalled for {}s", budget.as_secs()))?
        .context("write")
}

/// Remaining silence budget, measured from the last sign of life.
///
/// Every write draws from this single window, so no sequence of writes can
/// push the give-up point beyond one [`HUB_SILENCE`] past the last frame.
fn remaining(last_frame: Instant) -> Duration {
    HUB_SILENCE.saturating_sub(last_frame.elapsed())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let url = ws_url(&args.server, args.insecure)?;
    // Reported once at startup. install.sh hardens this unit with
    // ProtectHome=yes, which mounts a tmpfs over /home; where /home is its own
    // filesystem the totals then omit it. The unit file owns that decision, but
    // the discrepancy must not go unreported.
    for mount in collect::shadowed_mounts(&collect::read_text("/proc/self/mounts")) {
        eprintln!("{mount} is covered by another mount and is not counted toward disk totals");
    }
    let mut collector = Collector::new();
    let mut wait = 0u64;

    loop {
        // Set by `session` once the handshake completes, so a connect that
        // never finished cannot pass its CONNECT_DEADLINE off as a session
        // that ran. `None` means never connected, which keeps the backoff
        // doubling.
        let mut connected = None;
        let mut rejected = false;
        if let Err(e) = session(&url, &args.token, &mut collector, args.interval, &mut connected).await {
            eprintln!("session ended: {e:#}");
            rejected = token_rejected(&e);
            if rejected {
                eprintln!(
                    "the hub refused this node's token; it was probably rotated in the panel. \
                     Reinstall the agent, or put the new token in /opt/monitor/agent.env and \
                     restart monitor-agent. Retrying slowly in case the hub is wrong"
                );
            }
        }
        wait = reconnect_wait(wait, connected.map_or(Duration::ZERO, |t: Instant| t.elapsed()), rejected);
        // A fleet that shared a hub restart is released by the same backoff
        // expiry; the jitter spreads the reconnects over the two seconds that
        // follow rather than landing every handshake on the same one.
        tokio::time::sleep(Duration::from_millis(wait * 1_000 + jitter_millis())).await;
    }
}

/// Whether the failure names a refusal of this node's token rather than a
/// transport problem: the handshake completed and was answered, with HTTP 401
/// or 403.
///
/// The panel retires tokens from its own page, and a retired token is refused
/// this way forever. Without telling the two apart, the agent retries the
/// refused handshake on the ordinary backoff for as long as it runs -- a crash
/// loop a few bytes quieter than a crash.
fn token_rejected(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.downcast_ref::<WsError>().is_some_and(|ws| {
            matches!(ws, WsError::Http(response) if response.status().as_u16() == 401 || response.status().as_u16() == 403)
        })
    })
}

/// Somewhere inside [0, 2) seconds, different on every call.
///
/// `RandomState` is seeded from the OS, so two of its hashers answer
/// differently even in the same process at the same nanosecond; a dedicated
/// RNG crate is not worth a dependency for one small number.
fn jitter_millis() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64),
    );
    hasher.finish() % 2_000
}

/// Backoff before the next connection attempt, derived from the previous wait
/// and the duration of the session that just ended -- measured from the
/// handshake, so a peer that swallows a connect for the whole
/// [`CONNECT_DEADLINE`] earns no credit.
///
/// A session that reported for a while proves the hub reachable and the token
/// valid, so the wait resets to one second. Only short-lived sessions keep
/// doubling, which keeps an agent off a hub in a crash loop.
///
/// A refused token holds at [`TOKEN_RETRY`] instead: the answer will be the
/// same until a human intervenes, and an interval measured in minutes rather
/// than seconds keeps the journal readable while the agent still picks up a
/// corrected token (or a hub that was wrong about the refusal) on its own.
const TOKEN_RETRY: u64 = 600;
fn reconnect_wait(previous: u64, lasted: Duration, rejected: bool) -> u64 {
    if rejected {
        TOKEN_RETRY.max(previous)
    } else if lasted >= Duration::from_secs(30) {
        1
    } else {
        (previous * 2).clamp(1, 60)
    }
}

/// Deadline covering all three stages of establishing a connection.
///
/// Only the TCP handshake has a deadline of its own; the TLS exchange and the
/// HTTP upgrade have none, so a peer that accepts and then goes silent would
/// leave `connect_async` pending indefinitely, and the agent running without
/// reporting or logging.
///
/// Deliberately generous: a healthy connect takes a quarter of a second, the
/// slowest measured sixty. This is not a latency budget but the point past
/// which nothing is expected to arrive.
const CONNECT_DEADLINE: Duration = Duration::from_secs(120);

/// The hub sends one kind of message, a probe list a few hundred bytes long.
/// Tungstenite's 64 MiB default would hand the peer this process's entire
/// memory budget.
const MAX_MESSAGE: usize = 64 * 1024;

/// How long the agent waits for any frame from the hub before giving up.
///
/// The hub pings every 30 seconds and drops an agent silent for 120. Without a
/// matching watchdog, a one-way path failure -- an expired NAT entry, a route
/// gone dark -- leaves the agent writing into a socket the kernel retransmits
/// on for fifteen minutes, long after the panel has marked the node offline.
///
/// Staying under the hub's own timeout makes the agent give up first, bounding
/// recovery at this constant rather than at tcp_retries2.
const HUB_SILENCE: Duration = Duration::from_secs(90);

/// One connection: handshake, then report until the socket closes.
async fn session(
    url: &str,
    token: &str,
    collector: &mut Collector,
    interval: u64,
    connected: &mut Option<Instant>,
) -> Result<()> {
    let mut request = url.into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().context("token is not header-safe")?);
    let config =
        WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let connect = tokio_tungstenite::connect_async_with_config(request, Some(config), false);
    let (mut ws, _) = tokio::time::timeout(CONNECT_DEADLINE, connect)
        .await
        .with_context(|| format!("no connection after {}s", CONNECT_DEADLINE.as_secs()))?
        .context("connect")?;
    eprintln!("connected");
    *connected = Some(Instant::now());
    // The clock starts at the handshake and the hello below draws from it like
    // every other write, so no two writes can each claim a full HUB_SILENCE.
    let mut last_frame = Instant::now();

    send(&mut ws, notify("hello", serde_json::to_value(collector.facts().await)?), remaining(last_frame))
        .await?;

    let (result_tx, mut result_rx) = mpsc::channel::<Message>(64);
    let mut ping_tasks: Vec<(PingTask, tokio::task::JoinHandle<()>)> = Vec::new();
    let mut ticker = tokio::time::interval(Duration::from_secs(interval));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let result = loop {
        tokio::select! {
            _ = ticker.tick() => {
                let m = serde_json::to_value(collector.collect().await)?;
                if let Err(e) = send(&mut ws, notify("report", m), remaining(last_frame)).await { break Err(e); }
            }
            // Rebuilt each pass from the last frame, so silence costs exactly
            // HUB_SILENCE rather than a polling interval more. Kept separate
            // from the report tick, which --interval can stretch to an hour.
            _ = tokio::time::sleep(remaining(last_frame)) => {
                break Err(anyhow!("no frame from the hub in {}s", HUB_SILENCE.as_secs()));
            }
            Some(msg) = result_rx.recv() => {
                if let Err(e) = send(&mut ws, msg, remaining(last_frame)).await { break Err(e); }
            }
            incoming = ws.next() => {
                // Any frame proves the path alive, including the hub's
                // heartbeat ping -- the only one on an otherwise idle link.
                last_frame = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<Rpc>(&text) {
                        Ok(rpc) if rpc.method == "ping.tasks" => {
                            match serde_json::from_value::<Vec<PingTask>>(rpc.params) {
                                Ok(tasks) => respawn_ping_tasks(&mut ping_tasks, tasks, &result_tx),
                                // Named rather than silent: a hub and an agent
                                // that disagree on the task list otherwise show
                                // nothing anywhere -- probes stop running with
                                // no line in any log to say why.
                                Err(e) => eprintln!("hub sent a ping.tasks list this agent cannot read: {e}"),
                            }
                        }
                        Ok(rpc) => {
                            eprintln!("hub sent an unknown method {:?}; ignored", rpc.method);
                        }
                        Err(e) => {
                            eprintln!("hub sent a frame this agent cannot parse: {e}");
                        }
                    },
                    // Ping included: tungstenite queues the pong itself and
                    // sends it on the next read; a manual reply would duplicate it.
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break Err(e.into()),
                    None => break Ok(()),
                }
            }
        }
    };

    for (_, handle) in ping_tasks {
        handle.abort();
    }
    result
}

/// Ceiling on concurrent probe loops.
///
/// A task serialises to about forty bytes, so one [`MAX_MESSAGE`] frame could
/// request some fifteen hundred; at the five-second interval floor that is
/// hundreds of outbound connects per second to hub-chosen addresses, which on
/// a shared VPS reads as a port scan and acts as an amplifier. A compromised
/// or merely buggy hub is within the threat model, so the list is bounded
/// rather than trusted.
const MAX_PING_TASKS: usize = 64;

/// Replaces the running probe loops with the hub's current task list, leaving
/// unchanged tasks in place so their timers survive a push.
fn respawn_ping_tasks(
    running: &mut Vec<(PingTask, tokio::task::JoinHandle<()>)>,
    mut wanted: Vec<PingTask>,
    tx: &mpsc::Sender<Message>,
) {
    if wanted.len() > MAX_PING_TASKS {
        // Silent truncation would leave no record of which probes run.
        eprintln!("hub asked for {} ping tasks, running {MAX_PING_TASKS}", wanted.len());
        wanted.truncate(MAX_PING_TASKS);
    }
    running.retain(|(task, handle)| {
        let keep =
            wanted.iter().any(|w| w.id == task.id && w.target == task.target && w.interval == task.interval);
        if !keep {
            handle.abort();
        }
        keep
    });
    // Spread the first round across at most one second. Incremental pushes
    // retain running timers, so the DNS queue still has to handle coincidences.
    let count = wanted.len();
    for (index, task) in wanted.into_iter().enumerate() {
        if running.iter().any(|(t, _)| t.id == task.id) {
            continue;
        }
        let (tx, spawned) = (tx.clone(), task.clone());
        let handle = tokio::spawn(async move {
            let offset = Duration::from_millis((1000 * index / count) as u64);
            let mut ticker = tokio::time::interval_at(
                Instant::now() + offset,
                Duration::from_secs(spawned.interval.clamp(5, 3600)),
            );
            // As with the report ticker, missed ticks must not fire back to
            // back: the default burst behaviour would turn one stalled
            // resolution into a rapid series of connects.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Logged once per probe per session: a resolver that overruns does
            // so every round, and the resulting gap would otherwise be
            // unexplained.
            let mut said = false;
            loop {
                ticker.tick().await;
                let Some(latency) = tcp_ping(&spawned.target).await else {
                    if !std::mem::replace(&mut said, true) {
                        eprintln!(
                            "{}: name resolution runs past {}ms, so these rounds report no sample \
                             rather than a loss",
                            spawned.target,
                            HANDSHAKE_DEADLINE.as_millis()
                        );
                    }
                    let missed =
                        notify("ping.result", serde_json::json!({"task_id":spawned.id,"skipped":true}));
                    if tx.send(missed).await.is_err() {
                        return;
                    }
                    continue;
                };
                let msg =
                    notify("ping.result", serde_json::json!({"task_id": spawned.id, "latency_ms": latency}));
                if tx.send(msg).await.is_err() {
                    return;
                }
            }
        });
        running.push((task, handle));
    }
}

/// Deadline for one handshake, deliberately under the kernel's first SYN
/// retransmit.
///
/// Linux arms its initial SYN timer at one second. A longer wait turns a
/// dropped SYN into a late success, reporting the retransmit timer plus the
/// round trip as latency.
///
/// Cutting it short guarantees that every reading belongs to a handshake
/// completed on the first SYN, and that a dropped one becomes -1. The cost is
/// that a link whose genuine round trip exceeds this reads as unreachable.
const HANDSHAKE_DEADLINE: Duration = Duration::from_millis(900);

/// How many of a name's addresses one probe attempts.
///
/// Each dead address costs a [`HANDSHAKE_DEADLINE`], and a probe must not
/// outlast the five-second floor on its own interval.
const MAX_PING_ADDRS: usize = 3;

/// Round-trip time of a TCP handshake in milliseconds; -1 when no address
/// answered within [`HANDSHAKE_DEADLINE`], `None` when the name could not be
/// resolved in that time.
///
/// The two failure modes must stay distinct. -1 is the protocol's word for a
/// target that did not answer, and the hub folds every negative reading into a
/// bucket's packet loss, so returning it for a slow resolver would draw loss on
/// a link that dropped nothing. An overrun resolution is a sample not taken,
/// which is not a reading of zero.
///
/// The name is resolved before the clock starts: `TcpStream::connect` on a
/// hostname resolves first and connects second, which would fold resolver
/// latency into every sample. glibc caches nothing, so this happens each round.
async fn tcp_ping(target: &str) -> Option<i32> {
    if let Ok(addr) = target.parse::<std::net::SocketAddr>() {
        return Some(handshake(std::iter::once(addr)).await);
    }
    // Waiting in the FIFO queue and resolving share one deadline. A slow
    // resolver retains its permit until the blocking job actually terminates.
    static DNS_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
    let deadline = Instant::now() + HANDSHAKE_DEADLINE;
    let permit = tokio::time::timeout_at(deadline, DNS_GATE.acquire()).await.ok()?.ok()?;
    // Keep the permit attached to the lookup task so a timed-out `getaddrinfo`
    // continues holding its slot until the kernel actually returns.
    let target = target.to_owned();
    let lookup = tokio::spawn(async move {
        let _permit = permit;
        tokio::net::lookup_host(target).await
    });
    let Ok(Ok(resolved)) = tokio::time::timeout_at(deadline, lookup).await else {
        return None;
    };
    // A resolution error is an unreachable target, which is what -1 reports.
    // Only the deadline above is ambiguous.
    let Ok(addresses) = resolved else { return Some(-1) };
    Some(handshake(addresses).await)
}

/// Round-trip time of the first address that completes a handshake.
///
/// The clock restarts on each address, so a dead one contributes nothing;
/// summing them would report the accumulated wait as latency.
///
/// Every failure advances to the next address, refusals included. glibc
/// returns the v6 address first, and on a host whose v6 has no route stopping
/// there would permanently report a target reachable over v4 as down.
async fn handshake(addresses: impl Iterator<Item = std::net::SocketAddr>) -> i32 {
    for address in addresses.take(MAX_PING_ADDRS) {
        let started = std::time::Instant::now();
        if let Ok(Ok(_)) = tokio::time::timeout(HANDSHAKE_DEADLINE, TcpStream::connect(address)).await {
            return started.elapsed().as_millis().min(i32::MAX as u128) as i32;
        }
    }
    -1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_restart_costs_a_second_while_an_unreachable_one_still_backs_off() {
        // Nothing on the other end: double to the ceiling and hold. Zero is
        // what the caller passes for a connect that never completed, so a
        // stalled attempt cannot be credited as a session that ran.
        let mut wait = 0;
        let climb: Vec<u64> = (0..8)
            .map(|_| {
                wait = reconnect_wait(wait, Duration::ZERO, false);
                wait
            })
            .collect();
        assert_eq!(climb, [1, 2, 4, 8, 16, 32, 60, 60]);

        // A session that ran resets the wait however high it had climbed:
        // the hub-restart case.
        assert_eq!(reconnect_wait(60, Duration::from_secs(3600), false), 1);
        // Connected but dropped too early to prove anything: still a retreat.
        assert_eq!(reconnect_wait(4, Duration::from_secs(29), false), 8);
        // A refused token holds at TOKEN_RETRY and never shortens below it,
        // however long the (failed) handshake appeared to last.
        assert_eq!(reconnect_wait(1, Duration::ZERO, true), TOKEN_RETRY);
        assert_eq!(reconnect_wait(TOKEN_RETRY, Duration::from_secs(3600), true), TOKEN_RETRY);
    }

    /// The refusal the agent must distinguish from a network problem: the
    /// handshake reached the hub, the hub answered, and the answer was 401.
    /// Anything else -- transport errors, a successful upgrade wrapped in an
    /// error, a 502 from a proxy -- is a transport problem and must not park
    /// the agent on the ten-minute wait.
    #[test]
    fn only_an_http_refusal_of_the_token_counts_as_one() {
        use tokio_tungstenite::tungstenite::http::Response;

        let refused = |code| {
            anyhow::Error::new(WsError::Http(Box::new(Response::builder().status(code).body(None).unwrap())))
        };
        assert!(token_rejected(&refused(401)));
        assert!(token_rejected(&refused(403)));
        assert!(!token_rejected(&refused(500)));
        assert!(!token_rejected(&refused(502)));
        // Wrapped the way `session` returns it: the context must not hide the
        // cause from the chain.
        let wrapped = refused(401).context("connect");
        assert!(token_rejected(&wrapped));
        // A transport failure is not a refusal, whatever its flavour.
        assert!(!token_rejected(&anyhow::Error::new(WsError::ConnectionClosed)));
        assert!(!token_rejected(&anyhow::anyhow!("no connection after 120s")));
    }

    /// An argument nobody recognised is the one route a token takes into the
    /// journal: written as `--token=<token>` it is what `parse` is handed, and
    /// stderr is where the error goes, on every restart of a unit that cannot
    /// start. The message names the argument and never its value.
    #[test]
    fn an_unknown_argument_is_refused_without_repeating_it() {
        let refused = parse(std::iter::once("--token=not-for-the-journal".to_string()))
            .err()
            .expect("the unknown argument is refused")
            .to_string();
        assert!(refused.contains("unknown argument"), "{refused}");
        assert!(!refused.contains("not-for-the-journal"), "{refused}");
        // And says what to write instead.
        assert!(refused.contains("--token <token>"), "{refused}");

        // A well-formed command line still parses, values included.
        let args = parse(
            ["--server", "https://hub.example.com", "--token", "t0k3n", "--insecure"]
                .iter()
                .map(|s| s.to_string()),
        )
        .unwrap();
        assert_eq!(args.server, "https://hub.example.com");
        assert_eq!(args.token, "t0k3n");
        assert!(args.insecure);
        assert_eq!(args.interval, 1);
    }

    #[test]
    fn ws_url_upgrades_scheme_and_refuses_plaintext_to_remote() {
        assert_eq!(ws_url("https://hub.example.com/", false).unwrap(), "wss://hub.example.com/api/agent/ws");
        assert_eq!(ws_url("HTTPS://hub.example.com/", false).unwrap(), "wss://hub.example.com/api/agent/ws");
        assert!(ws_url("HTTP://hub.example.com/", false).is_err());
        assert_eq!(ws_url("http://LOCALHOST:28080", false).unwrap(), "ws://LOCALHOST:28080/api/agent/ws");
        assert_eq!(ws_url("http://127.0.0.1:28080", false).unwrap(), "ws://127.0.0.1:28080/api/agent/ws");
        // A bare host defaults to TLS rather than leaking the token.
        assert!(ws_url("hub.example.com", false).unwrap().starts_with("wss://"));
        assert!(ws_url("http://hub.example.com", false).is_err());
        // Bracketed IPv6 loopback is not remote.
        assert_eq!(ws_url("http://[::1]:28080", false).unwrap(), "ws://[::1]:28080/api/agent/ws");
        assert_eq!(ws_url("http://localhost:28080", false).unwrap(), "ws://localhost:28080/api/agent/ws");
        // A name that merely begins like the loopback net belongs to someone
        // else: the host is parsed, not prefix-matched.
        assert!(ws_url("http://127.attacker.example/", false).is_err());
        // Fail closed: a mapped literal is not read as loopback either.
        assert!(ws_url("http://[::ffff:127.0.0.1]:28080", false).is_err());
        // Userinfo places a loopback address where the host check looks and
        // another name where the socket goes; http::Uri resolves this authority's
        // host to evil.example.com. --insecure skips the plaintext refusal, so the
        // check cannot live inside it.
        assert!(ws_url("http://127.0.0.1:28080@evil.example.com/", false).is_err());
        assert!(ws_url("http://127.0.0.1:28080@evil.example.com/", true).is_err());
        assert!(ws_url("https://hub.example.com@evil.example.com/", false).is_err());
        // No token anywhere in the URL; it travels in a header.
        assert!(!ws_url("https://hub.example.com", false).unwrap().contains("token"));
    }

    /// `--insecure` covers a hub reached at ip:port with no TLS: it permits the
    /// plaintext hop and suppresses the bare-host TLS upgrade, which would
    /// otherwise dial wss:// at a port that cannot answer.
    #[test]
    fn insecure_allows_plaintext_to_a_remote_hub_and_stops_upgrading_bare_hosts() {
        assert_eq!(
            ws_url("http://203.0.113.10:28080", true).unwrap(),
            "ws://203.0.113.10:28080/api/agent/ws"
        );
        assert_eq!(ws_url("203.0.113.10:28080", true).unwrap(), "ws://203.0.113.10:28080/api/agent/ws");
        // An explicit https:// hub stays on TLS: the flag permits plaintext
        // rather than forcing it.
        assert_eq!(ws_url("https://hub.example.com", true).unwrap(), "wss://hub.example.com/api/agent/ws");
    }

    #[tokio::test]
    async fn tcp_ping_measures_success_and_reports_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { while listener.accept().await.is_ok() {} });
        // A loopback handshake completes within a millisecond, so this reads 0
        // either way; what it pins is the contract that reachable is
        // non-negative and unreachable is -1.
        assert!(tcp_ping(&addr.to_string()).await.unwrap() >= 0);
        assert_eq!(tcp_ping("127.0.0.1:1").await, Some(-1), "nothing is listening there");
        // A failed resolution is an unreachable target, not a missing sample.
        // std rejects this port before the resolver is reached, so the
        // assertion needs no network.
        assert_eq!(tcp_ping("127.0.0.1:99999").await, Some(-1), "an unresolvable target is unreachable");

        // First address dead: a dual-stack target on a host whose v6 goes
        // nowhere. The probe advances rather than reporting it unreachable.
        let dead: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(handshake([dead, addr].into_iter()).await >= 0, "a dead address must not end the probe");
        assert_eq!(handshake([dead, dead].into_iter()).await, -1, "every address failed");
        // Past the ceiling the remainder are skipped; a long address list
        // would otherwise hold a probe past its own interval.
        assert_eq!(
            handshake([dead, dead, dead, addr].into_iter()).await,
            -1,
            "a fourth address is not tried"
        );
    }

    /// The deadline must stay under the kernel's first SYN retransmit, or a
    /// dropped SYN returns as roughly 1200ms of apparent latency -- the 1s timer
    /// plus the round trip. Such readings cluster at 1200ms and 3200ms, the
    /// signature of a retransmit rather than a slow link.
    #[test]
    fn the_handshake_deadline_stays_under_the_kernels_syn_timer() {
        assert!(
            HANDSHAKE_DEADLINE < Duration::from_secs(1),
            "a deadline at or past the 1s initial RTO lets retransmits be reported as latency"
        );
    }

    /// The hub pings every 30s and drops an agent silent for 120s. Both ends of
    /// this window are load-bearing and neither is visible from this file.
    ///
    /// The bound holds only because the watchdog sleeps to a deadline and each
    /// write draws from what remains of that same deadline; the two structures
    /// enforcing that are asserted separately below.
    #[test]
    fn the_agent_gives_up_on_a_silent_hub_before_the_hub_gives_up_on_it() {
        assert!(
            HUB_SILENCE < Duration::from_secs(120),
            "past the hub's own timeout the agent stops being what recovers the connection"
        );
        assert!(HUB_SILENCE > Duration::from_secs(60), "two lost heartbeats are a blip, not a dead link");
    }

    /// A sink that never accepts: the socket whose peer has stopped reading,
    /// which is the case the write deadline exists for.
    struct NeverDrains;

    impl Sink<Message> for NeverDrains {
        type Error = WsError;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), WsError>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), WsError> {
            unreachable!("never ready")
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), WsError>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), WsError>> {
            std::task::Poll::Pending
        }
    }

    /// Every write draws from one clock started at the handshake, so a session
    /// gives up exactly HUB_SILENCE after its last sign of life regardless of
    /// how many writes stalled in between. The hello is the first such write.
    #[tokio::test(start_paused = true)]
    async fn a_slow_hello_cannot_push_the_give_up_point_past_the_hubs_own_timeout() {
        let handshake = Instant::now();
        assert_eq!(remaining(handshake), HUB_SILENCE, "the first write gets the whole budget");

        // A stalled hello must fail at the budget it was handed, not one of
        // its own.
        assert!(send(&mut NeverDrains, notify("hello", serde_json::json!({})), remaining(handshake))
            .await
            .is_err());
        assert_eq!(handshake.elapsed(), HUB_SILENCE, "the stall costs the budget, no more");

        // Afterwards the give-up moment stays at last_frame + HUB_SILENCE:
        // spent plus remaining is always that one window.
        for spent in [0, 30, 89, 90, 200] {
            let last_frame = Instant::now();
            tokio::time::advance(Duration::from_secs(spent)).await;
            assert_eq!(
                last_frame.elapsed() + remaining(last_frame),
                HUB_SILENCE.max(last_frame.elapsed()),
                "{spent}s in, the budget must not push the deadline out"
            );
        }
    }

    #[tokio::test]
    async fn a_full_round_records_all_64_results() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tasks =
            (0..64).map(|id| PingTask { id, interval: 5, target: format!("127.0.0.1:{port}") }).collect();
        let (tx, mut rx) = mpsc::channel(64);
        let mut running = Vec::new();
        respawn_ping_tasks(&mut running, tasks, &tx);
        let mut seen = std::collections::HashSet::new();
        tokio::time::timeout(Duration::from_secs(4), async {
            while seen.len() < 64 {
                let msg = rx.recv().await.unwrap();
                let v: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                assert!(v["params"]["latency_ms"].as_i64().unwrap() >= 0);
                assert!(seen.insert(v["params"]["task_id"].as_i64().unwrap()));
            }
        })
        .await
        .unwrap();
        for (_, task) in running {
            task.abort();
        }
    }

    #[test]
    fn ping_tasks_keep_their_timers_unless_the_task_changed() {
        // The runtime flavour the binary uses.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _g = rt.enter();
        let (tx, _rx) = mpsc::channel(8);
        let mut running = Vec::new();
        let task = |id, target: &str, interval| PingTask { id, target: target.into(), interval };

        respawn_ping_tasks(&mut running, vec![task(1, "a:1", 60), task(2, "b:2", 60)], &tx);
        assert_eq!(running.len(), 2);
        let (first, second) = (running[0].1.id(), running[1].1.id());

        // Task 1 unchanged, task 2 retargeted, task 3 added.
        respawn_ping_tasks(
            &mut running,
            vec![task(1, "a:1", 60), task(2, "c:3", 60), task(3, "d:4", 60)],
            &tx,
        );
        assert_eq!(running.len(), 3);
        assert_eq!(running[0].1.id(), first, "unchanged task must not be restarted");
        // A task whose target changed must be torn down, or it keeps probing
        // the old address.
        assert_ne!(running[1].1.id(), second, "a retargeted task must be restarted");

        // Interval 0 must not take the probe down: tokio's interval panics on
        // a zero period, and a panicked task stops reporting silently.
        respawn_ping_tasks(&mut running, vec![task(9, "e:5", 0)], &tx);
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(50)).await });
        assert!(!running[0].1.is_finished(), "a zero interval must be clamped, not panic the probe");

        // One 64 KiB frame could carry some fifteen hundred of these; the
        // agent enforces its own ceiling rather than trusting the count.
        let flood = (0..500).map(|id| task(id, "f:6", 60)).collect();
        respawn_ping_tasks(&mut running, flood, &tx);
        assert_eq!(running.len(), MAX_PING_TASKS, "the hub does not choose how many probes run");
    }
}
