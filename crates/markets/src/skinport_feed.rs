//! Skinport public sale feed: individual `sold` prints over Socket.IO. Read-only.
//!
//! See https://docs.skinport.com/websocket/sale-feed.
//! - Socket.IO (Engine.IO v4) over a websocket at `wss://skinport.com`, with the msgpack
//!   parser (`socket.io-msgpack-parser`); keyless. The polling transport is refused, so
//!   only the websocket transport is used, and no `t=` timestamp query is sent.
//! - Join with `saleFeedJoin {currency, locale, appid}` (730 CS2, 252490 Rust). The server
//!   forgets subscriptions on disconnect, so every connection joins again.
//! - `saleFeed` events carry `{eventType, sales: [...]}`; `eventType` is `listed`, `sold`,
//!   `price_changed` or `canceled`. `salePrice` is in cents of `currency`.
//! - Observed on the live feed: `saleId` is `null`, so the listing's `productId`
//!   identifies a sale, and no sale timestamp is sent, so the receive time is recorded on
//!   its own. Every sale record also carries the seller's `steamid`, which is not kept.
//!
//! This socket is separate from the REST client in [`crate::skinport`]: it uses none of
//! the shared `/v1/items` + `/v1/sales/history` quota and does not affect the engines.

use std::time::Duration;

use chrono::{DateTime, Utc};
use cs2_arb_core::{Clock, Error, Money, Platform, Result, SkinportFeedSale};
use futures_util::{SinkExt, StreamExt};
use rmpv::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::USER_AGENT;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub const SALE_FEED_URL: &str = "wss://skinport.com/socket.io/?EIO=4&transport=websocket";

const PACKET_CONNECT: u64 = 0;
const PACKET_DISCONNECT: u64 = 1;
const PACKET_EVENT: u64 = 2;
const PACKET_CONNECT_ERROR: u64 = 4;

#[derive(Debug, Clone)]
pub struct SaleFeedConfig {
    pub url: String,
    /// Optional `socks5://` / `socks5h://` proxy, e.g. the VPS Proton route.
    pub proxy_url: Option<String>,
    pub app_id: u32,
    /// First reconnect delay; doubles per consecutive failure up to `max_backoff`.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// A connection that stayed up this long resets the backoff.
    pub stable_after: Duration,
    /// Handshake and Socket.IO connect deadline.
    pub connect_timeout: Duration,
}

impl SaleFeedConfig {
    pub fn new(app_id: u32) -> Self {
        Self {
            url: SALE_FEED_URL.into(),
            proxy_url: None,
            app_id,
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(300),
            stable_after: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(30),
        }
    }

    /// Delay before reconnect attempt `failures` (1-based), with up to 25% jitter added.
    pub fn backoff(&self, failures: u32, jitter: f64) -> Duration {
        let base = self
            .min_backoff
            .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1).min(30)))
            .min(self.max_backoff);
        base.mul_f64(1.0 + jitter.clamp(0.0, 1.0) * 0.25)
    }
}

/// One decoded websocket frame of the feed.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// Engine.IO open: the server's ping interval and timeout.
    Open {
        ping_interval: Duration,
        ping_timeout: Duration,
    },
    Ping,
    Close,
    Connected,
    ConnectError(String),
    Disconnected,
    Event {
        name: String,
        payload: Value,
    },
    Other,
}

pub fn decode_text(text: &str) -> Result<Frame> {
    let Some(kind) = text.chars().next() else {
        return Ok(Frame::Other);
    };
    Ok(match kind {
        '0' => {
            let open: serde_json::Value = serde_json::from_str(&text[1..])
                .map_err(|err| Error::InvalidData(format!("Skinport feed open packet: {err}")))?;
            let millis = |key: &str| {
                open.get(key)
                    .and_then(serde_json::Value::as_u64)
                    .map(Duration::from_millis)
                    .ok_or_else(|| {
                        Error::InvalidData(format!("Skinport feed open packet lacks {key}"))
                    })
            };
            Frame::Open {
                ping_interval: millis("pingInterval")?,
                ping_timeout: millis("pingTimeout")?,
            }
        }
        '1' => Frame::Close,
        '2' => Frame::Ping,
        _ => Frame::Other,
    })
}

pub fn decode_binary(bytes: &[u8]) -> Result<Frame> {
    let packet = rmpv::decode::read_value(&mut &bytes[..])
        .map_err(|err| Error::InvalidData(format!("Skinport feed msgpack: {err}")))?;
    let kind = field(&packet, "type").and_then(Value::as_u64);
    let data = field(&packet, "data");
    Ok(match kind {
        Some(PACKET_CONNECT) => Frame::Connected,
        Some(PACKET_DISCONNECT) => Frame::Disconnected,
        Some(PACKET_CONNECT_ERROR) => Frame::ConnectError(
            data.and_then(|data| field(data, "message"))
                .and_then(Value::as_str)
                .unwrap_or("connect refused")
                .to_owned(),
        ),
        Some(PACKET_EVENT) => match data.and_then(Value::as_array).map(Vec::as_slice) {
            Some([name, payload, ..]) => match name.as_str() {
                Some(name) => Frame::Event {
                    name: name.to_owned(),
                    payload: payload.clone(),
                },
                None => Frame::Other,
            },
            _ => Frame::Other,
        },
        _ => Frame::Other,
    })
}

/// Socket.IO CONNECT to the default namespace.
pub fn connect_packet() -> Vec<u8> {
    encode(&map(vec![
        ("type", Value::from(PACKET_CONNECT)),
        ("nsp", Value::from("/")),
    ]))
}

/// `saleFeedJoin` for `app_id`, priced in USD so `salePrice` is USD cents.
pub fn join_packet(app_id: u32) -> Vec<u8> {
    let join = map(vec![
        ("currency", Value::from("USD")),
        ("locale", Value::from("en")),
        ("appid", Value::from(app_id)),
    ]);
    encode(&map(vec![
        ("type", Value::from(PACKET_EVENT)),
        (
            "data",
            Value::Array(vec![Value::from("saleFeedJoin"), join]),
        ),
        ("nsp", Value::from("/")),
    ]))
}

/// The `sold` prints in a `saleFeed` payload for `app_id`, in USD cents.
///
/// Other event types (`listed`, `price_changed`, `canceled`), other apps or currencies,
/// and records without a product id, name or positive price are skipped, never guessed.
pub fn sold_prints(
    payload: &Value,
    app_id: u32,
    received_at: DateTime<Utc>,
) -> Vec<SkinportFeedSale> {
    if field(payload, "eventType").and_then(Value::as_str) != Some("sold") {
        return Vec::new();
    }
    let Some(sales) = field(payload, "sales").and_then(Value::as_array) else {
        return Vec::new();
    };
    sales
        .iter()
        .filter_map(|sale| {
            let str_of = |key| field(sale, key).and_then(Value::as_str);
            if str_of("saleStatus") != Some("sold") || str_of("currency") != Some("USD") {
                return None;
            }
            if field(sale, "appid").and_then(Value::as_u64) != Some(u64::from(app_id)) {
                return None;
            }
            let price = field(sale, "salePrice")
                .and_then(Value::as_i64)
                .filter(|cents| *cents > 0)?;
            Some(SkinportFeedSale {
                platform: Platform::Skinport,
                app_id,
                product_id: field(sale, "productId").and_then(Value::as_u64)?,
                asset_id: field(sale, "assetId").and_then(Value::as_u64),
                market_hash_name: str_of("marketHashName")
                    .filter(|name| !name.is_empty())?
                    .to_owned(),
                price: Money(price),
                float_value: field(sale, "wear")
                    .and_then(Value::as_f64)
                    .filter(|wear| (0.0..=1.0).contains(wear)),
                pattern: field(sale, "pattern")
                    .and_then(Value::as_u64)
                    .and_then(|pattern| u32::try_from(pattern).ok()),
                received_at,
            })
        })
        .collect()
}

/// Why one connection ended.
#[derive(Debug)]
pub enum SessionEnd {
    Stopped,
    Closed(String),
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Hold the feed open until `stop` turns true, reconnecting with capped exponential
/// backoff, and hand each batch of `sold` prints to `sink`. A `sink` error ends the run.
pub async fn run<F, Fut>(
    config: &SaleFeedConfig,
    clock: &dyn Clock,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut sink: F,
) -> Result<()>
where
    F: FnMut(Vec<SkinportFeedSale>) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut failures = 0u32;
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        let ended = session(config, clock, &mut stop, &mut sink).await;
        match ended {
            Ok(SessionEnd::Stopped) => return Ok(()),
            Err(err @ Error::Storage(_)) => return Err(err),
            Ok(SessionEnd::Closed(reason)) => {
                tracing::warn!(app_id = config.app_id, %reason, "Skinport sale feed closed")
            }
            Err(err) => {
                tracing::warn!(app_id = config.app_id, error = %err, "Skinport sale feed failed")
            }
        }
        if started.elapsed() >= config.stable_after {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let delay = config.backoff(failures, rand::random::<f64>());
        tracing::info!(
            app_id = config.app_id,
            ?delay,
            failures,
            "reconnecting to the Skinport sale feed"
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = stop.changed() => return Ok(()),
        }
    }
}

async fn session<F, Fut>(
    config: &SaleFeedConfig,
    clock: &dyn Clock,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    sink: &mut F,
) -> Result<SessionEnd>
where
    F: FnMut(Vec<SkinportFeedSale>) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut socket = tokio::time::timeout(config.connect_timeout, connect(config))
        .await
        .map_err(|_| Error::Network("Skinport sale feed connect timed out".into()))??;
    let (ping_interval, ping_timeout) = loop {
        match next_frame(&mut socket, config.connect_timeout).await? {
            Some(Frame::Open {
                ping_interval,
                ping_timeout,
            }) => break (ping_interval, ping_timeout),
            Some(_) => continue,
            None => return Ok(SessionEnd::Closed("closed before open".into())),
        }
    };
    send(&mut socket, Message::binary(connect_packet())).await?;
    loop {
        match next_frame(&mut socket, config.connect_timeout).await? {
            Some(Frame::Connected) => break,
            Some(Frame::ConnectError(message)) => {
                return Err(Error::Network(format!(
                    "Skinport sale feed refused connect: {message}"
                )))
            }
            Some(Frame::Ping) => send(&mut socket, Message::text("3")).await?,
            Some(_) => continue,
            None => return Ok(SessionEnd::Closed("closed before connect".into())),
        }
    }
    send(&mut socket, Message::binary(join_packet(config.app_id))).await?;
    tracing::info!(app_id = config.app_id, "joined the Skinport sale feed");
    // The server pings every `ping_interval`; silence past interval + timeout is a dead link.
    let silence = ping_interval + ping_timeout;
    loop {
        let frame = tokio::select! {
            frame = next_frame(&mut socket, silence) => frame?,
            _ = stop.changed() => {
                let _ = socket.close(None).await;
                return Ok(SessionEnd::Stopped);
            }
        };
        match frame {
            None | Some(Frame::Close) => return Ok(SessionEnd::Closed("server closed".into())),
            Some(Frame::Disconnected) => return Ok(SessionEnd::Closed("server disconnect".into())),
            Some(Frame::Ping) => send(&mut socket, Message::text("3")).await?,
            Some(Frame::Event { name, payload }) if name == "saleFeed" => {
                let prints = sold_prints(&payload, config.app_id, clock.now());
                if !prints.is_empty() {
                    sink(prints).await?;
                }
            }
            Some(_) => {}
        }
    }
}

async fn connect(config: &SaleFeedConfig) -> Result<Socket> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|err| Error::InvalidConfig(format!("Skinport sale feed URL: {err}")))?;
    request
        .headers_mut()
        .insert(USER_AGENT, HeaderValue::from_static(crate::USER_AGENT));
    let uri = request.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| Error::InvalidConfig("Skinport sale feed URL has no host".into()))?
        .to_owned();
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("ws") {
        80
    } else {
        443
    });
    let stream = match &config.proxy_url {
        Some(proxy) => {
            let proxy = reqwest::Url::parse(proxy)
                .map_err(|err| Error::InvalidConfig(format!("SKINPORT_PROXY_URL: {err}")))?;
            if !matches!(proxy.scheme(), "socks5" | "socks5h") {
                return Err(Error::InvalidConfig(
                    "the Skinport sale feed only supports a socks5:// or socks5h:// proxy".into(),
                ));
            }
            let address = (
                proxy.host_str().unwrap_or_default(),
                proxy.port().unwrap_or(1080),
            );
            let target = (host.as_str(), port);
            let tunnel = if proxy.username().is_empty() {
                tokio_socks::tcp::Socks5Stream::connect(address, target).await
            } else {
                tokio_socks::tcp::Socks5Stream::connect_with_password(
                    address,
                    target,
                    proxy.username(),
                    proxy.password().unwrap_or_default(),
                )
                .await
            };
            tunnel
                .map_err(|err| Error::Network(format!("Skinport sale feed proxy: {err}")))?
                .into_inner()
        }
        None => TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|err| Error::Network(format!("Skinport sale feed connect: {err}")))?,
    };
    let (socket, _) = tokio_tungstenite::client_async_tls(request, stream)
        .await
        .map_err(|err| Error::Network(format!("Skinport sale feed handshake: {err}")))?;
    Ok(socket)
}

async fn next_frame(socket: &mut Socket, wait: Duration) -> Result<Option<Frame>> {
    let message = tokio::time::timeout(wait, socket.next())
        .await
        .map_err(|_| Error::Network("Skinport sale feed went silent".into()))?;
    match message {
        None => Ok(None),
        Some(Err(err)) => Err(Error::Network(format!("Skinport sale feed: {err}"))),
        Some(Ok(Message::Text(text))) => decode_text(&text).map(Some),
        Some(Ok(Message::Binary(bytes))) => decode_binary(&bytes).map(Some),
        Some(Ok(Message::Close(_))) => Ok(None),
        Some(Ok(_)) => Ok(Some(Frame::Other)),
    }
}

async fn send(socket: &mut Socket, message: Message) -> Result<()> {
    socket
        .send(message)
        .await
        .map_err(|err| Error::Network(format!("Skinport sale feed send: {err}")))
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .as_map()?
        .iter()
        .find(|(name, _)| name.as_str() == Some(key))
        .map(|(_, value)| value)
}

fn map(entries: Vec<(&str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(key, value)| (Value::from(key), value))
            .collect(),
    )
}

fn encode(value: &Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, value).expect("writing msgpack to a Vec cannot fail");
    bytes
}
