use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use cs2_arb_backtest::{integrated::MarketDepth, Secrets};
use cs2_arb_core::{
    BuyOrder, EmptyListingPoll, Error, FeeSchedules, Game, ItemId, Listing, MarketClient,
    MarketEvent, Platform, PriceSnapshot, Result, Sale, SystemClock,
};
use cs2_arb_events::queue::MarketHistory;
use cs2_arb_events::EventQueue;
use cs2_arb_markets::{
    CsFloatClient, CsFloatConfig, CsFloatCredentials, DMarketClient, DMarketConfig,
    DMarketCredentials, NetGate, RequestGate, ResilientMarket, SkinportClient, SkinportConfig,
    WaxpeerClient, WindowLimit,
};
use cs2_arb_net::{NetConfig, RateLimit, RateLimiter, TokioClock, DEFAULT_ENDPOINT};
use cs2_arb_sim::wear::quote_bucket;

use crate::peg_runner::BidRefresh;
use crate::{bundled_snapshots, watch, Inputs, Market};

type MarketClients = Vec<(Platform, Box<dyn MarketClient>)>;

pub struct MarketSources<'a> {
    pub secrets: &'a Secrets,
    pub base_url_override: Option<&'a str>,
}

impl MarketSources<'_> {
    fn override_base_url(&self, base_url: &mut String) {
        if let Some(url) = self.base_url_override {
            *base_url = url.into();
        }
    }
}

pub fn dmarket_credentials(secrets: &Secrets) -> Result<DMarketCredentials> {
    let (public, secret) = secrets.require_dmarket()?;
    DMarketCredentials::from_hex(public.expose_secret(), secret.expose_secret())
}

pub fn select_platforms(
    game: Game,
    requested: Vec<Market>,
    allowlist: &[Platform],
    explicit_allowlist: bool,
) -> Result<Vec<Platform>> {
    let platforms = if requested.is_empty() {
        if explicit_allowlist {
            allowlist.to_vec()
        } else {
            match game {
                Game::Cs2 => vec![Platform::Skinport, Platform::CsFloat],
                Game::Rust => vec![Platform::Skinport, Platform::Waxpeer],
            }
        }
    } else {
        requested.into_iter().map(Platform::from).collect()
    };
    for &platform in &platforms {
        if !game.supports_market(platform) {
            return Err(Error::InvalidConfig(format!(
                "{platform:?} is not supported for {game:?}"
            )));
        }
        if !allowlist.contains(&platform) {
            return Err(Error::InvalidConfig(format!(
                "{platform:?} is not enabled in markets"
            )));
        }
    }
    Ok(platforms)
}

#[allow(clippy::too_many_arguments)]
fn make_clients(
    source: &str,
    fees: &FeeSchedules,
    platforms: Vec<Platform>,
    game: Game,
    instant_sale: bool,
    waxpeer_api_key: Option<String>,
    database: &str,
    sources: &MarketSources<'_>,
) -> Result<MarketClients> {
    let net = NetConfig::from_toml(source)?;
    let skinport_limit = skinport_window_limit(&net);
    let skinport_quota_path = skinport_shared_quota_path(database);
    let gate: Arc<dyn RequestGate> = Arc::new(NetGate(Arc::new(build_limiter(&net, &platforms)?)));
    let clock = Arc::new(SystemClock);
    let mut seen = HashSet::new();
    let mut clients: Vec<(Platform, Box<dyn MarketClient>)> = Vec::new();
    for platform in platforms.into_iter().filter(|p| seen.insert(*p)) {
        let schedule = fees.get(platform);
        let client: Box<dyn MarketClient> = match platform {
            Platform::Skinport => {
                let mut config = SkinportConfig {
                    game,
                    tradable_only: true,
                    shared_quota_path: skinport_quota_path.clone(),
                    items_limit: skinport_limit,
                    sales_history_limit: skinport_limit,
                    ..SkinportConfig::default()
                };
                if let Some(url) = sources.base_url_override {
                    config.base_url = url.into();
                } else {
                    if let Some(base_url) = non_empty_env("SKINPORT_BASE_URL") {
                        tracing::info!(
                            base_url = %redact_url_for_log(&base_url),
                            "routing Skinport through SKINPORT_BASE_URL"
                        );
                        config.base_url = base_url;
                    }
                    if let Some(proxy_url) = non_empty_env("SKINPORT_PROXY_URL") {
                        tracing::info!(
                            proxy = %redact_url_for_log(&proxy_url),
                            "routing Skinport through SKINPORT_PROXY_URL"
                        );
                        config.proxy_url = Some(proxy_url);
                    }
                }
                Box::new(ResilientMarket::new(
                    SkinportClient::with_config(schedule, config, gate.clone(), clock.clone())?,
                    net.retry,
                ))
            }
            Platform::Waxpeer => {
                let mut client = if let Some(url) = sources.base_url_override {
                    WaxpeerClient::with_base_url(schedule, game, url, gate.clone(), clock.clone())?
                } else {
                    WaxpeerClient::new(schedule, game, gate.clone(), clock.clone())?
                };
                if instant_sale {
                    client = client.with_detailed_buy_orders(waxpeer_api_key.clone());
                }
                Box::new(ResilientMarket::new(client, net.retry))
            }
            Platform::CsFloat => {
                let credentials = sources
                    .secrets
                    .csfloat_api_key
                    .as_ref()
                    .map(|key| CsFloatCredentials::new(key.expose_secret()))
                    .transpose()?;
                let mut config = CsFloatConfig::default();
                if sources.base_url_override.is_some() {
                    sources.override_base_url(&mut config.base_url);
                } else if let Some(proxy_url) = non_empty_env("CSFLOAT_PROXY_URL") {
                    tracing::info!(
                        proxy = %redact_url_for_log(&proxy_url),
                        "routing CSFloat through CSFLOAT_PROXY_URL"
                    );
                    config.proxy_url = Some(proxy_url);
                }
                Box::new(ResilientMarket::new(
                    CsFloatClient::with_config(
                        schedule,
                        config,
                        credentials,
                        gate.clone(),
                        clock.clone(),
                    )?,
                    net.retry,
                ))
            }
            Platform::DMarket => {
                let credentials = dmarket_credentials(sources.secrets)?;
                let mut config = DMarketConfig::for_game(game);
                sources.override_base_url(&mut config.base_url);
                Box::new(ResilientMarket::new(
                    DMarketClient::with_config(
                        schedule,
                        config,
                        credentials,
                        gate.clone(),
                        clock.clone(),
                    )?,
                    net.retry,
                ))
            }
        };
        clients.push((platform, client));
    }
    Ok(clients)
}

fn skinport_window_limit(net: &NetConfig) -> WindowLimit {
    let mut combined: Option<WindowLimit> = None;
    for entry in net
        .endpoints
        .iter()
        .filter(|entry| entry.platform == Platform::Skinport)
    {
        let limit = WindowLimit {
            max_requests: entry.limit.capacity(),
            window: entry.limit.window() + entry.limit.safety_margin(),
        };
        combined = Some(match combined {
            None => limit,
            Some(existing) => WindowLimit {
                max_requests: existing.max_requests.min(limit.max_requests),
                window: existing.window.max(limit.window),
            },
        });
    }
    combined.unwrap_or(WindowLimit::SKINPORT)
}

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(crate) fn redact_url_for_log(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return "<invalid-url>".into();
    };
    let authority = match rest.find(['/', '?', '#']) {
        Some(idx) => &rest[..idx],
        None => rest,
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() {
        return "<invalid-url>".into();
    }
    format!("{scheme}://{host}")
}

fn skinport_shared_quota_path(database: &str) -> Option<PathBuf> {
    let trimmed = database.trim();
    if trimmed.is_empty() || trimmed.contains(":memory:") || trimmed.contains("mode=memory") {
        return None;
    }
    let without_query = trimmed.split_once('?').map_or(trimmed, |(path, _)| path);
    let path_str = without_query
        .strip_prefix("sqlite://")
        .or_else(|| without_query.strip_prefix("sqlite:"))
        .unwrap_or(without_query);
    if path_str.is_empty() {
        return None;
    }
    let db_path = Path::new(path_str);
    let resolved = std::fs::canonicalize(db_path).unwrap_or_else(|_| {
        match (db_path.parent(), db_path.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                std::fs::canonicalize(parent)
                    .map(|canon| canon.join(name))
                    .unwrap_or_else(|_| db_path.to_path_buf())
            }
            _ => db_path.to_path_buf(),
        }
    });
    let mut path = resolved.into_os_string();
    path.push(".skinport-quota.json");
    Some(PathBuf::from(path))
}

fn build_limiter(net: &NetConfig, platforms: &[Platform]) -> Result<RateLimiter> {
    let mut limiter = net.build_limiter(Arc::new(TokioClock))?;
    if platforms.contains(&Platform::Waxpeer)
        && !net.endpoints.iter().any(|entry| {
            entry.platform == Platform::Waxpeer
                && (entry.name == DEFAULT_ENDPOINT
                    || entry.path.as_deref() == Some(DEFAULT_ENDPOINT))
        })
    {
        limiter.register(
            Platform::Waxpeer,
            DEFAULT_ENDPOINT,
            RateLimit::new(1, Duration::from_secs(6))?,
        )?;
    }
    Ok(limiter)
}

#[allow(clippy::too_many_arguments)]
pub async fn collect(
    config: &str,
    fees: &FeeSchedules,
    platforms: Vec<Platform>,
    samples: u16,
    interval_seconds: u64,
    database: &str,
    branch_update_window_hours: Option<i64>,
    game: Game,
    instant_sale: bool,
    peg_dmarket: bool,
    sales_lookback_days: i64,
    max_listing_age: TimeDelta,
    history_retention: TimeDelta,
    replay_from: Option<DateTime<Utc>>,
    sources: &MarketSources<'_>,
) -> Result<(Inputs, MarketHistory)> {
    let sales_lookback = TimeDelta::try_days(sales_lookback_days)
        .ok_or_else(|| Error::InvalidConfig("live sales lookback is out of range".into()))?;
    let assets = bundled_snapshots(game)?;
    let mut seen = HashSet::new();
    let items: Vec<ItemId> = assets
        .into_iter()
        .map(|quote| quote.item)
        .filter(|item| seen.insert(item.clone()))
        .collect();
    let waxpeer_api_key = instant_sale
        .then(|| std::env::var("WAXPEER_API_KEY").ok())
        .flatten();
    let waxpeer_has_key = waxpeer_api_key.is_some();
    let clients = make_clients(
        config,
        fees,
        platforms,
        game,
        instant_sale,
        waxpeer_api_key,
        database,
        sources,
    )?;
    let queue = EventQueue::open(database).await?;
    let mut events = Vec::new();
    if game == Game::Cs2 {
        events = watch::recover_branch_updates(&queue, branch_update_window_hours).await?;
        // Restore already-consumed opens after a process restart. Later closes come through the queue.
        for window in queue.open_windows_at(game.app_id(), Utc::now()).await? {
            events.push(MarketEvent::PanicWindowOpened {
                branch: window.branch,
                opened_at: window.opened_at,
            });
        }
    }
    let mut snapshots = Vec::new();
    let mut regime_quotes = Vec::new();
    let mut bid_refreshes = Vec::new();
    let mut empty_listing_polls = Vec::new();
    let mut depth = MarketDepth::default();
    let mut forbidden_platforms = HashSet::new();
    let started_at = Utc::now();
    // DMarket prints already in events.db are not fetched again: each poll asks only for
    // prints newer than the latest stored one, and the stored tape is merged back in below.
    let incremental =
        |platform| polls_sales_incrementally(platform, history_retention, sales_lookback);
    let mut stored_sales = queue
        .load_market_history(game, started_at - sales_lookback, started_at)
        .await?
        .sales;
    stored_sales.retain(|sale| {
        incremental(sale.platform)
            && seen.contains(&sale.item)
            && clients.iter().any(|(active, _)| *active == sale.platform)
    });
    let mut latest_sales = latest_sale_times(&stored_sales);
    for sample in 0..samples {
        if sample > 0 {
            tokio::time::sleep(Duration::from_secs(interval_seconds)).await;
        }
        let since = Utc::now()
            .checked_sub_signed(sales_lookback)
            .ok_or_else(|| Error::InvalidConfig("live sales cutoff is out of range".into()))?;
        let mut books = Vec::new();
        for (platform, client) in &clients {
            if forbidden_platforms.contains(platform) {
                continue;
            }
            for item in &items {
                let listings = match client.list_listings(item).await {
                    Ok(listings) => listings,
                    Err(Error::RateLimited { .. }) => continue,
                    Err(error) => {
                        tracing::warn!(?platform, %error, "read-only listing request skipped");
                        if *platform == Platform::Skinport
                            && matches!(error, Error::HttpStatus { status: 403, .. })
                        {
                            forbidden_platforms.insert(*platform);
                            break;
                        }
                        continue;
                    }
                };
                let item_since = incremental_since(&latest_sales, *platform, item, since);
                match client.recent_sales(item, item_since).await {
                    Ok(sales) => {
                        if incremental(*platform) {
                            note_latest_sales(&mut latest_sales, &sales);
                        }
                        depth.add_sales(sales);
                    }
                    Err(Error::RateLimited { .. }) => {}
                    Err(error) => {
                        tracing::warn!(?platform, %error, "read-only sales request skipped")
                    }
                }
                if polls_bids(*platform, instant_sale, waxpeer_has_key)
                    || (*platform == Platform::DMarket && peg_dmarket)
                {
                    match client.poll_buy_orders(item).await {
                        Ok((orders, observed_at)) => {
                            record_bid_poll(
                                &mut bid_refreshes,
                                *platform,
                                item,
                                orders,
                                observed_at.unwrap_or_else(Utc::now),
                            );
                        }
                        Err(Error::RateLimited { .. }) => {}
                        Err(error) => {
                            tracing::warn!(?platform, %error, "read-only buy-orders request skipped")
                        }
                    }
                }
                books.push((*platform, item.clone(), listings));
            }
        }
        let at = Utc::now();
        for (platform, item, listings) in books {
            let mut best = BTreeMap::new();
            for listing in &listings {
                if !quotable(listing, at, max_listing_age) {
                    continue;
                }
                if let Ok(bucket) = quote_bucket(item.wear_tier, listing.float_value) {
                    best.entry(bucket.map(|bucket| bucket as u8))
                        .and_modify(|quote: &mut PriceSnapshot| {
                            quote.price = quote.price.min(listing.price);
                        })
                        .or_insert_with(|| PriceSnapshot {
                            platform,
                            item: item.clone(),
                            float_bucket: bucket,
                            price: listing.price,
                            observed_at: if platform == Platform::Skinport {
                                listing.observed_at
                            } else {
                                at
                            },
                        });
                }
            }
            if best.is_empty() {
                empty_listing_polls.push(EmptyListingPoll {
                    at,
                    platform,
                    item: item.clone(),
                });
            }
            for mut quote in best.into_values() {
                regime_quotes.push(quote.clone());
                quote.observed_at = at;
                snapshots.push(quote);
            }
            depth.replace_listings(at, platform, item, listings);
        }
        if game == Game::Cs2 {
            watch::drain(&queue, &mut events).await?;
        }
    }
    // A paper-trading run replays from its start, so nothing after it is pruned.
    let retain_since = replay_from.map_or(started_at - history_retention, |from| {
        from.min(started_at - history_retention)
    });
    queue
        .record_market_history(
            game,
            &regime_quotes,
            depth.sales(),
            &bid_refreshes,
            &empty_listing_polls,
            retain_since,
        )
        .await?;
    if snapshots.is_empty() {
        return Err(Error::InvalidData(
            "no usable quotes from the selected read-only markets".into(),
        ));
    }
    let fetched: HashSet<_> = depth
        .sales()
        .iter()
        .map(|sale| (sale.platform, sale.id.clone()))
        .collect();
    depth.add_sales(
        stored_sales
            .into_iter()
            .filter(|sale| !fetched.contains(&(sale.platform, sale.id.clone()))),
    );
    let mut history = queue
        .load_market_history(game, started_at - history_retention, Utc::now())
        .await?;
    let in_scope = |platform, item: &ItemId| {
        seen.contains(item) && clients.iter().any(|(active, _)| *active == platform)
    };
    history
        .snapshots
        .retain(|quote| in_scope(quote.platform, &quote.item));
    history
        .sales
        .retain(|sale| in_scope(sale.platform, &sale.item));
    Ok((
        Inputs {
            snapshots,
            events,
            depth,
            buy_orders: Vec::new(),
            bid_refreshes,
            has_observed_bids: true,
            cleared_listings: empty_listing_polls,
        },
        history,
    ))
}

/// Only DMarket pages its sales tape, and the stored tape stands in for a full fetch only
/// when retention covers the whole lookback.
fn polls_sales_incrementally(
    platform: Platform,
    retention: TimeDelta,
    lookback: TimeDelta,
) -> bool {
    platform == Platform::DMarket && retention >= lookback
}

/// Prints can be published slightly out of order, so incremental polls re-read this much
/// before the latest stored sale. Duplicates are dropped by sale id.
const SALES_POLL_OVERLAP: TimeDelta = TimeDelta::hours(1);

fn latest_sale_times(sales: &[Sale]) -> HashMap<(Platform, ItemId), DateTime<Utc>> {
    let mut latest = HashMap::new();
    note_latest_sales(&mut latest, sales);
    latest
}

fn note_latest_sales(latest: &mut HashMap<(Platform, ItemId), DateTime<Utc>>, sales: &[Sale]) {
    for sale in sales {
        let entry = latest
            .entry((sale.platform, sale.item.clone()))
            .or_insert(sale.sold_at);
        *entry = (*entry).max(sale.sold_at);
    }
}

fn incremental_since(
    latest: &HashMap<(Platform, ItemId), DateTime<Utc>>,
    platform: Platform,
    item: &ItemId,
    lookback_floor: DateTime<Utc>,
) -> DateTime<Utc> {
    latest
        .get(&(platform, item.clone()))
        .map_or(lookback_floor, |at| {
            (*at - SALES_POLL_OVERLAP).max(lookback_floor)
        })
}

fn record_bid_poll(
    refreshes: &mut Vec<BidRefresh>,
    platform: Platform,
    item: &ItemId,
    bids: Vec<BuyOrder>,
    at: DateTime<Utc>,
) {
    refreshes.push(BidRefresh {
        at,
        platform,
        item: item.clone(),
        bids,
    });
}

fn polls_bids(platform: Platform, instant_sale: bool, waxpeer_has_key: bool) -> bool {
    match platform {
        Platform::CsFloat => true,
        Platform::DMarket => instant_sale,
        Platform::Waxpeer => !instant_sale || waxpeer_has_key,
        Platform::Skinport => false,
    }
}

fn quotable(listing: &Listing, at: DateTime<Utc>, max_age: TimeDelta) -> bool {
    listing.price.0 > 0
        && listing.quantity > 0
        && listing.trade_locked_until.is_none_or(|until| until <= at)
        && at - listing.observed_at <= max_age
}

#[cfg(test)]
mod tests {
    #[test]
    fn live_bid_poll_publishes_one_atomic_tick_and_empty_poll_clears() {
        let at = Utc::now();
        let later = at + TimeDelta::seconds(1);
        let completed_at = later + TimeDelta::milliseconds(1);
        let platform = Platform::Waxpeer;
        let item = ItemId {
            market_hash_name: "Alien Red".into(),
            wear_tier: cs2_arb_core::WearTier::NotApplicable,
        };
        let bid = |observed_at| BuyOrder {
            platform,
            item: item.clone(),
            float_bucket: None,
            price: cs2_arb_core::Money(100),
            quantity: 1,
            observed_at,
        };
        let mut refreshes = Vec::new();
        record_bid_poll(
            &mut refreshes,
            platform,
            &item,
            vec![bid(later), bid(at)],
            later,
        );
        record_bid_poll(&mut refreshes, platform, &item, Vec::new(), completed_at);
        assert_eq!(
            refreshes
                .iter()
                .map(|refresh| (refresh.at, refresh.bids.len()))
                .collect::<Vec<_>>(),
            [(later, 2), (completed_at, 0)]
        );
        assert_eq!(refreshes[0].bids[0].observed_at, refreshes[0].at);
        assert_eq!(refreshes[0].bids[1].observed_at, at);
    }

    #[test]
    fn unsupported_bid_polls_do_not_create_refreshes() {
        assert!(!polls_bids(Platform::Skinport, true, true));
        assert!(!polls_bids(Platform::Waxpeer, true, false));
        assert!(polls_bids(Platform::Waxpeer, true, true));
        assert!(polls_bids(Platform::Waxpeer, false, false));
        assert!(polls_bids(Platform::DMarket, true, false));
    }

    #[test]
    fn sales_polls_start_from_the_latest_stored_print() {
        use chrono::TimeZone;
        use cs2_arb_core::{Money, WearTier};
        let at = |h| Utc.with_ymd_and_hms(2026, 11, 29, h, 0, 0).unwrap();
        let item = ItemId {
            market_hash_name: "Alien Red".into(),
            wear_tier: WearTier::NotApplicable,
        };
        let sale = |id: &str, sold_at| Sale {
            id: id.into(),
            platform: Platform::DMarket,
            item: item.clone(),
            price: Money(11_800),
            float_value: None,
            sold_at,
            verified: true,
        };
        let mut latest = latest_sale_times(&[sale("a", at(3)), sale("b", at(6))]);
        let floor = at(0);
        assert_eq!(
            incremental_since(&latest, Platform::DMarket, &item, floor),
            at(5)
        );
        assert_eq!(
            incremental_since(&latest, Platform::CsFloat, &item, floor),
            floor
        );
        assert_eq!(
            incremental_since(&latest, Platform::DMarket, &item, at(10)),
            at(10)
        );
        note_latest_sales(&mut latest, &[sale("c", at(9))]);
        let days = TimeDelta::days;
        assert!(polls_sales_incrementally(
            Platform::DMarket,
            days(40),
            days(37)
        ));
        assert!(!polls_sales_incrementally(
            Platform::DMarket,
            days(30),
            days(37)
        ));
        assert!(!polls_sales_incrementally(
            Platform::CsFloat,
            days(40),
            days(37)
        ));
        assert!(!polls_sales_incrementally(
            Platform::Skinport,
            days(40),
            days(37)
        ));
        assert_eq!(
            incremental_since(&latest, Platform::DMarket, &item, floor),
            at(8)
        );
    }

    #[test]
    fn redact_url_for_log_strips_proxy_credentials() {
        assert_eq!(
            redact_url_for_log("socks5h://alice:secret@127.0.0.1:40000"),
            "socks5h://127.0.0.1:40000"
        );
        assert_eq!(
            redact_url_for_log("https://relay.example.com/secret-path?token=xyz"),
            "https://relay.example.com"
        );
        assert_eq!(redact_url_for_log("not-a-url"), "<invalid-url>");
    }

    #[test]
    fn sqlite_urls_and_paths_share_one_skinport_quota_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("events.db");
        let plain = skinport_shared_quota_path(db.to_str().unwrap()).unwrap();
        let with_scheme =
            skinport_shared_quota_path(&format!("sqlite://{}?mode=rwc", db.display())).unwrap();
        let with_short_scheme =
            skinport_shared_quota_path(&format!("sqlite:{}", db.display())).unwrap();
        assert_eq!(plain, with_scheme);
        assert_eq!(plain, with_short_scheme);
        assert!(skinport_shared_quota_path(":memory:").is_none());
        assert!(skinport_shared_quota_path("sqlite:file:mem?mode=memory").is_none());
    }
    use super::*;

    #[test]
    fn live_quote_selection_respects_listing_age_overrides() {
        let now = Utc::now();
        let listing = Listing {
            id: "listing".into(),
            platform: Platform::Waxpeer,
            item: ItemId {
                market_hash_name: "Alien Red".into(),
                wear_tier: cs2_arb_core::WearTier::NotApplicable,
            },
            price: cs2_arb_core::Money(100),
            quantity: 1,
            float_value: None,
            observed_at: now - TimeDelta::minutes(15),
            trade_locked_until: None,
        };
        assert!(quotable(&listing, now, TimeDelta::minutes(20)));
        assert!(!quotable(&listing, now, TimeDelta::minutes(10)));
    }

    #[test]
    fn waxpeer_live_reads_get_a_limit_even_without_rate_limit_config() {
        let net = NetConfig::from_toml("markets = ['waxpeer']").unwrap();
        let limiter = build_limiter(&net, &[Platform::Waxpeer]).unwrap();
        for endpoint in [
            cs2_arb_markets::waxpeer::PRICES,
            cs2_arb_markets::waxpeer::BUY_ORDERS,
        ] {
            assert!(limiter.resolve(endpoint.platform, endpoint.path).is_ok());
        }
    }
}
