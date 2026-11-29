//! `skinport-feed`: record Skinport's live `sold` prints into the events store.
//!
//! A long-running process of its own (one per game), so a dropped socket never touches
//! the engines' 120 s polls or the shared Skinport REST quota.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use cs2_arb_core::{Clock, Error, Game, Result, SystemClock};
use cs2_arb_events::EventQueue;
use cs2_arb_markets::skinport_feed::{self, SaleFeedConfig};
use serde::Deserialize;

use crate::live::{non_empty_env, redact_url_for_log};

#[derive(Deserialize, Default)]
#[serde(default)]
struct FeedSettings {
    game: Game,
    market_history: FeedRetention,
}

#[derive(Deserialize)]
#[serde(default)]
struct FeedRetention {
    retention_days: u32,
}

impl Default for FeedRetention {
    fn default() -> Self {
        Self { retention_days: 10 }
    }
}

pub async fn run(config: &str, database: &str, seconds: Option<u64>) -> Result<()> {
    let settings: FeedSettings =
        toml::from_str(config).map_err(|err| Error::InvalidConfig(err.message().to_owned()))?;
    if settings.market_history.retention_days == 0 {
        return Err(Error::InvalidConfig(
            "market_history.retention_days must be at least 1".into(),
        ));
    }
    let retention = TimeDelta::try_days(i64::from(settings.market_history.retention_days))
        .ok_or_else(|| {
            Error::InvalidConfig("market_history.retention_days is out of range".into())
        })?;
    let mut feed = SaleFeedConfig::new(settings.game.app_id());
    if let Some(proxy_url) = non_empty_env("SKINPORT_PROXY_URL") {
        tracing::info!(
            proxy = %redact_url_for_log(&proxy_url),
            "routing the Skinport sale feed through SKINPORT_PROXY_URL"
        );
        feed.proxy_url = Some(proxy_url);
    }
    let queue = EventQueue::open(database).await?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let sink_queue = queue.clone();
    let sink_clock = clock.clone();
    let app_id = feed.app_id;
    let mut recorder = tokio::spawn(async move {
        skinport_feed::run(&feed, sink_clock.as_ref(), receiver, |prints| {
            let queue = sink_queue.clone();
            let retain_since = prints[0].received_at - retention;
            async move {
                let inserted = queue
                    .record_skinport_feed_sales(app_id, &prints, retain_since)
                    .await?;
                tracing::info!(
                    app_id,
                    received = prints.len(),
                    inserted,
                    "recorded Skinport sale-feed prints"
                );
                Ok(())
            }
        })
        .await
    });
    let shutdown = async {
        match seconds {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    };
    // A recorder that ends on its own (a storage error) must end the process so systemd
    // restarts it, rather than leave it running without recording.
    let finished = tokio::select! {
        finished = &mut recorder => finished,
        () = shutdown => {
            let _ = stop.send(true);
            recorder.await
        }
    };
    let result =
        finished.map_err(|err| Error::Storage(format!("Skinport sale feed task: {err}")))?;
    queue.close().await;
    result
}
