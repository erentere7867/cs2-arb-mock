//! Event-driven dip strategy (mock only).
//!
//! Per price series (platform + item + float bucket by default, see
//! [`DipConfig::per_platform`]) keep a rolling 30-day window of observed prices. A buy is
//! signalled when **all** of:
//!
//! 1. `price <= mean - k_sigma * std_dev` of the *prior* window (the triggering observation
//!    is excluded from its own baseline), with at least `min_samples` prior observations;
//! 2. recent sales on the quote's venue meet the minimum count and exceed the preceding
//!    baseline sales rate by the configured multiplier;
//! 3. an update/panic window derived from [`MarketEvent`]s is active at the observation time.
//! 4. the price is no more than `max_drop_pct` below the mean.
//!
//! [`DipBaseline::RobustLog`] replaces the mean and sample standard deviation of raw
//! observations with the median and scaled MAD of per-day median log prices. Skin prices
//! move multiplicatively and carry outliers (sticker crafts, fat-finger listings), and raw
//! observations over-weight whichever days were polled most; one log value per day fixes
//! all three. The band is then `exp(median - k_sigma * 1.4826 * MAD)`.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc, Weekday};
use cs2_arb_core::{
    Error, FloatBucket, ItemId, MarketEvent, Money, Order, OrderSide, Platform, PriceSnapshot,
    Result, Sale,
};
use serde::Deserialize;

use crate::{order_id, platform_slug};

/// How the dip baseline summarizes prior prices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DipBaseline {
    /// Mean and sample standard deviation of every prior observation, in cents.
    #[default]
    Raw,
    /// Median and 1.4826 * MAD of per-UTC-day median log prices. `min_samples` then
    /// counts days, and a baseline with zero dispersion never signals.
    RobustLog,
}

/// Scale factor that makes the median absolute deviation estimate a normal sigma.
const MAD_TO_SIGMA: f64 = 1.4826;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DipConfig {
    /// Rolling baseline length in days. Default 30.
    pub lookback_days: i64,
    /// Standard deviations below the mean required to trigger. Default 2.0.
    pub k_sigma: f64,
    /// Minimum prior observations in the baseline window (>= 2). Default 10.
    pub min_samples: usize,
    /// Liquidity window in days. Default 7.
    pub liquidity_window_days: i64,
    /// Minimum sales in the liquidity window. Default 10.
    pub min_sales_in_window: usize,
    /// Minimum recent sales rate relative to the preceding baseline. Default 1.5.
    pub volume_multiplier: f64,
    /// Reject quotes more than this percentage below the rolling mean. Default 30.
    pub max_drop_pct: f64,
    /// Liquidate unlocked lots if the current market median falls more than this far below cost.
    pub stop_loss_pct: f64,
    /// Liquidate unlocked lots at this age, measured from the buy fill.
    pub max_hold_days: i64,
    /// Count only sales flagged `verified`. Default true.
    pub require_verified_sales: bool,
    /// Units per signal. Default 1.
    pub quantity: u32,
    /// If set, a `BranchUpdated` event opens an update window of this many hours. `None`
    /// (default) means only explicit `PanicWindowOpened`/`Closed` events define windows.
    pub branch_update_window_hours: Option<i64>,
    /// If set, only events on these branches open windows. Default: all branches.
    pub branches: Option<Vec<String>>,
    /// Keep a separate baseline per platform (default true). When false, quotes for the
    /// same item and bucket on all platforms share one series.
    pub per_platform: bool,
    /// Baseline statistic. Default [`DipBaseline::Raw`].
    pub baseline: DipBaseline,
    /// Also add each verified sale's price to its venue's tier-level baseline series, so
    /// the baseline reaches back as far as the sales tape. Default false.
    pub baseline_from_sales: bool,
    /// A recurring update window on the first Thursday of every month, for games whose
    /// updates follow a fixed schedule instead of a watched branch. Default none.
    pub monthly_update: Option<MonthlyUpdateWindow>,
}

/// Opens a dip window at `open_utc_hour` on the first Thursday of each month for
/// `window_hours`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonthlyUpdateWindow {
    pub open_utc_hour: u32,
    pub window_hours: i64,
}

impl MonthlyUpdateWindow {
    fn start_in(&self, year: i32, month: u32) -> Option<DateTime<Utc>> {
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        let offset =
            (7 + Weekday::Thu.num_days_from_monday() - first.weekday().num_days_from_monday()) % 7;
        let day = first + Duration::days(i64::from(offset));
        Some(day.and_hms_opt(self.open_utc_hour, 0, 0)?.and_utc())
    }

    pub fn covers(&self, at: DateTime<Utc>) -> bool {
        let (year, month) = (at.year(), at.month());
        let previous = if month == 1 {
            (year - 1, 12)
        } else {
            (year, month - 1)
        };
        [(year, month), previous].into_iter().any(|(y, m)| {
            self.start_in(y, m)
                .is_some_and(|start| start <= at && at < start + Duration::hours(self.window_hours))
        })
    }
}

impl Default for DipConfig {
    fn default() -> Self {
        Self {
            lookback_days: 30,
            k_sigma: 2.0,
            min_samples: 10,
            liquidity_window_days: 7,
            min_sales_in_window: 10,
            volume_multiplier: 1.5,
            max_drop_pct: 30.0,
            stop_loss_pct: 25.0,
            max_hold_days: 21,
            require_verified_sales: true,
            quantity: 1,
            branch_update_window_hours: None,
            branches: None,
            per_platform: true,
            baseline: DipBaseline::Raw,
            baseline_from_sales: false,
            monthly_update: None,
        }
    }
}

impl DipConfig {
    pub fn validate(&self) -> Result<()> {
        let bad = |msg: &str| Err(Error::InvalidConfig(format!("dip: {msg}")));
        if self.lookback_days <= 0 || self.liquidity_window_days <= 0 {
            return bad("lookback_days and liquidity_window_days must be > 0");
        }
        if !self.k_sigma.is_finite() || self.k_sigma < 0.0 {
            return bad("k_sigma must be finite and >= 0");
        }
        if self.min_samples < 2 {
            return bad("min_samples must be >= 2");
        }
        if !self.volume_multiplier.is_finite() || self.volume_multiplier < 1.5 {
            return bad("volume_multiplier must be finite and >= 1.5");
        }
        if !self.max_drop_pct.is_finite() || !(0.0..100.0).contains(&self.max_drop_pct) {
            return bad("max_drop_pct must be finite and in [0, 100)");
        }
        if !self.stop_loss_pct.is_finite() || !(0.0..100.0).contains(&self.stop_loss_pct) {
            return bad("stop_loss_pct must be finite and in [0, 100)");
        }
        if self.max_hold_days <= 0 || Duration::try_days(self.max_hold_days).is_none() {
            return bad("max_hold_days must be positive and representable");
        }
        if self.quantity == 0 {
            return bad("quantity must be >= 1");
        }
        if matches!(self.branch_update_window_hours, Some(h) if h <= 0) {
            return bad("branch_update_window_hours must be > 0");
        }
        if let Some(window) = &self.monthly_update {
            if window.open_utc_hour > 23 || !(1..=24 * 28).contains(&window.window_hours) {
                return bad("monthly_update needs open_utc_hour <= 23 and window_hours in 1..=672");
            }
        }
        Ok(())
    }

    pub fn volume_history_days(&self) -> i64 {
        self.lookback_days
            .saturating_add(self.liquidity_window_days)
    }
}

/// Sample statistics (n - 1 denominator) of a price window, in cents.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RollingStats {
    pub count: usize,
    pub mean: f64,
    pub std_dev: f64,
}

impl RollingStats {
    /// `mean - k * std_dev`.
    pub fn lower_band(&self, k: f64) -> f64 {
        self.mean - k * self.std_dev
    }

    /// Standard score of `price`; `None` when the window has zero variance.
    pub fn z_score(&self, price: f64) -> Option<f64> {
        (self.std_dev > 0.0).then(|| (price - self.mean) / self.std_dev)
    }
}

/// Robust baseline of `(time, price)` points: one median log price per UTC day, then the
/// median of those days and their scaled MAD. Returns `(days, center_ln, sigma_ln)`;
/// `None` for fewer than two days.
pub fn robust_log_stats(points: &[(DateTime<Utc>, f64)]) -> Option<(usize, f64, f64)> {
    let mut by_day: std::collections::BTreeMap<chrono::NaiveDate, Vec<f64>> =
        std::collections::BTreeMap::new();
    for (at, price) in points {
        if *price > 0.0 {
            by_day.entry(at.date_naive()).or_default().push(price.ln());
        }
    }
    let mut daily: Vec<f64> = by_day
        .into_values()
        .map(|mut day| median_f64(&mut day))
        .collect();
    if daily.len() < 2 {
        return None;
    }
    let center = median_f64(&mut daily);
    let mut deviations: Vec<f64> = daily.iter().map(|v| (v - center).abs()).collect();
    Some((
        daily.len(),
        center,
        MAD_TO_SIGMA * median_f64(&mut deviations),
    ))
}

fn median_f64(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

/// Mean and sample standard deviation; `None` for fewer than two values.
pub fn rolling_stats(values: &[f64]) -> Option<RollingStats> {
    let n = values.len();
    if n < 2 {
        return None;
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
    Some(RollingStats {
        count: n,
        mean,
        std_dev: var.max(0.0).sqrt(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Window {
    branch: String,
    start: DateTime<Utc>,
    end: Option<DateTime<Utc>>,
}

/// Update/panic windows built from [`MarketEvent`]s. Windows are stored as time
/// intervals, so they can be queried at any historical time during a replay.
#[derive(Debug, Clone, Default)]
pub struct EventWindows {
    windows: Vec<Window>,
    branch_update_window: Option<Duration>,
    branches: Option<Vec<String>>,
    monthly_update: Option<MonthlyUpdateWindow>,
}

impl EventWindows {
    pub fn new(config: &DipConfig) -> Self {
        Self {
            windows: Vec::new(),
            branch_update_window: config.branch_update_window_hours.map(Duration::hours),
            branches: config.branches.clone(),
            monthly_update: config.monthly_update.clone(),
        }
    }

    fn branch_allowed(&self, branch: &str) -> bool {
        self.branches
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|b| b == branch))
    }

    pub fn apply(&mut self, event: &MarketEvent) {
        match event {
            MarketEvent::PanicWindowOpened { branch, opened_at } => {
                if !self.branch_allowed(branch) {
                    return;
                }
                let already_open = self
                    .windows
                    .iter()
                    .any(|w| &w.branch == branch && w.end.is_none() && w.start <= *opened_at);
                if !already_open {
                    self.windows.push(Window {
                        branch: branch.clone(),
                        start: *opened_at,
                        end: None,
                    });
                }
            }
            MarketEvent::PanicWindowClosed { branch, closed_at } => {
                if let Some(window) = self
                    .windows
                    .iter_mut()
                    .filter(|w| &w.branch == branch && w.end.is_none() && w.start <= *closed_at)
                    .max_by_key(|w| w.start)
                {
                    window.end = Some(*closed_at);
                }
            }
            MarketEvent::BranchUpdated {
                branch,
                observed_at,
                ..
            } => {
                if let Some(len) = self.branch_update_window {
                    if self.branch_allowed(branch) {
                        self.windows.push(Window {
                            branch: branch.clone(),
                            start: *observed_at,
                            end: Some(*observed_at + len),
                        });
                    }
                }
            }
        }
    }

    /// Whether any window covers `at` (start inclusive, end exclusive).
    pub fn is_active(&self, at: DateTime<Utc>) -> bool {
        self.monthly_update
            .as_ref()
            .is_some_and(|window| window.covers(at))
            || self
                .windows
                .iter()
                .any(|w| w.start <= at && w.end.is_none_or(|end| at < end))
    }

    /// Drops windows that ended before `before`.
    pub fn prune(&mut self, before: DateTime<Utc>) {
        self.windows
            .retain(|w| w.end.is_none_or(|end| end >= before));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SeriesKey {
    platform: Option<Platform>,
    item: ItemId,
    float_bucket: Option<FloatBucket>,
}

#[derive(Debug, Clone)]
struct SaleRecord {
    at: DateTime<Utc>,
    platform: Platform,
    id: String,
}

/// Diagnostic result of evaluating one snapshot against the dip rule.
#[derive(Debug, Clone, PartialEq)]
pub struct DipEvaluation {
    /// Baseline from prior observations in the lookback window; `None` if fewer than two.
    pub stats: Option<RollingStats>,
    /// `mean - k_sigma * std_dev` in cents, when stats exist.
    pub threshold: Option<f64>,
    pub enough_samples: bool,
    pub below_band: bool,
    pub within_max_drop: bool,
    pub sales_in_window: usize,
    pub baseline_volume: f64,
    pub liquid: bool,
    pub window_active: bool,
    /// Distance below the baseline in its own sigma units (log units for `RobustLog`).
    pub z_score: Option<f64>,
}

impl DipEvaluation {
    pub fn triggered(&self) -> bool {
        self.enough_samples
            && self.below_band
            && self.within_max_drop
            && self.liquid
            && self.window_active
    }
}

/// A dip buy signal with the mock order to submit.
#[derive(Debug, Clone, PartialEq)]
pub struct DipSignal {
    pub snapshot: PriceSnapshot,
    pub stats: RollingStats,
    pub threshold: f64,
    pub z_score: Option<f64>,
    pub sales_in_window: usize,
    pub order: Order,
}

/// Stateful dip detector. Feed it snapshots in (roughly) chronological order via
/// [`DipDetector::observe`], sales via [`DipDetector::record_sale`] and events via
/// [`DipDetector::apply_event`].
#[derive(Debug, Clone)]
pub struct DipDetector {
    config: DipConfig,
    prices: HashMap<SeriesKey, Vec<(DateTime<Utc>, f64)>>,
    sales: HashMap<ItemId, Vec<SaleRecord>>,
    windows: EventWindows,
}

impl DipDetector {
    pub fn new(config: DipConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            windows: EventWindows::new(&config),
            config,
            prices: HashMap::new(),
            sales: HashMap::new(),
        })
    }

    pub fn config(&self) -> &DipConfig {
        &self.config
    }

    pub fn windows(&self) -> &EventWindows {
        &self.windows
    }

    pub fn apply_event(&mut self, event: &MarketEvent) {
        self.windows.apply(event);
    }

    /// Records a sale for liquidity. Duplicate (platform, id) pairs are ignored.
    pub fn record_sale(&mut self, sale: &Sale) {
        if self.config.require_verified_sales && !sale.verified {
            return;
        }
        let records = self.sales.entry(sale.item.clone()).or_default();
        if records
            .iter()
            .any(|r| r.platform == sale.platform && r.id == sale.id)
        {
            return;
        }
        let pos = records.partition_point(|r| r.at <= sale.sold_at);
        records.insert(
            pos,
            SaleRecord {
                at: sale.sold_at,
                platform: sale.platform,
                id: sale.id.clone(),
            },
        );
        if self.config.baseline_from_sales {
            self.record_baseline_price(&PriceSnapshot {
                platform: sale.platform,
                item: sale.item.clone(),
                float_bucket: None,
                price: sale.price,
                observed_at: sale.sold_at,
            });
        }
    }

    pub fn record_sales(&mut self, sales: &[Sale]) {
        for sale in sales {
            self.record_sale(sale);
        }
    }

    /// Sales of `item` in `(at - liquidity_window, at]`.
    pub fn sales_in_window(&self, item: &ItemId, at: DateTime<Utc>) -> usize {
        let from = at - Duration::days(self.config.liquidity_window_days);
        self.sales.get(item).map_or(0, |records| {
            let lo = records.partition_point(|r| r.at <= from);
            let hi = records.partition_point(|r| r.at <= at);
            hi.saturating_sub(lo)
        })
    }

    fn key(&self, snapshot: &PriceSnapshot) -> SeriesKey {
        SeriesKey {
            platform: self.config.per_platform.then_some(snapshot.platform),
            item: snapshot.item.clone(),
            float_bucket: snapshot.float_bucket,
        }
    }

    /// Evaluates `snapshot` without recording it.
    pub fn evaluate(&self, snapshot: &PriceSnapshot) -> Result<DipEvaluation> {
        if snapshot.price.0 <= 0 {
            return Err(Error::InvalidData(
                "dip snapshot price must be positive".into(),
            ));
        }
        let at = snapshot.observed_at;
        let from = at - Duration::days(self.config.lookback_days);
        let prior: Vec<(DateTime<Utc>, f64)> = self
            .prices
            .get(&self.key(snapshot))
            .map(|series| {
                series
                    .iter()
                    .filter(|(t, _)| *t >= from && *t < at)
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        let price = snapshot.price.0 as f64;
        let k = self.config.k_sigma;
        let (stats, threshold, z_score, samples) = match self.config.baseline {
            DipBaseline::Raw => {
                let values: Vec<f64> = prior.iter().map(|(_, p)| *p).collect();
                let stats = rolling_stats(&values);
                (
                    stats,
                    stats.map(|s| s.lower_band(k)),
                    stats.and_then(|s| s.z_score(price)),
                    values.len(),
                )
            }
            DipBaseline::RobustLog => match robust_log_stats(&prior) {
                Some((days, center, sigma)) => {
                    // `mean` is the baseline price an exit reverts to (exp of the median
                    // log); `std_dev` is sigma converted to cents at that price.
                    let stats = RollingStats {
                        count: days,
                        mean: center.exp(),
                        std_dev: center.exp() * sigma,
                    };
                    let signals = sigma > 0.0;
                    (
                        Some(stats),
                        signals.then(|| (center - k * sigma).exp()),
                        signals.then(|| (price.ln() - center) / sigma),
                        days,
                    )
                }
                None => (None, None, None, 0),
            },
        };
        let current_from = at - Duration::days(self.config.liquidity_window_days);
        let baseline_from = current_from - Duration::days(self.config.lookback_days);
        let (mut sales_in_window, mut baseline_sales) = (0, 0);
        if let Some(records) = self.sales.get(&snapshot.item) {
            let start = records.partition_point(|record| record.at <= baseline_from);
            let end = records.partition_point(|record| record.at <= at);
            for record in &records[start..end] {
                if record.platform == snapshot.platform {
                    if record.at > current_from {
                        sales_in_window += 1;
                    } else {
                        baseline_sales += 1;
                    }
                }
            }
        }
        let baseline_volume = f64::from(baseline_sales) * self.config.liquidity_window_days as f64
            / self.config.lookback_days as f64;
        Ok(DipEvaluation {
            stats,
            threshold,
            enough_samples: samples >= self.config.min_samples,
            below_band: threshold.is_some_and(|t| price <= t),
            within_max_drop: stats
                .is_some_and(|s| price >= s.mean * (1.0 - self.config.max_drop_pct / 100.0)),
            sales_in_window,
            baseline_volume,
            liquid: baseline_sales > 0
                && sales_in_window >= self.config.min_sales_in_window
                && sales_in_window as f64 >= self.config.volume_multiplier * baseline_volume,
            window_active: self.windows.is_active(at),
            z_score,
        })
    }

    /// Evaluates `snapshot`, then adds it to its series. Returns a signal if triggered.
    pub fn observe(&mut self, snapshot: &PriceSnapshot) -> Result<Option<DipSignal>> {
        let eval = self.evaluate(snapshot)?;
        self.record_baseline_price(snapshot);
        self.prune(snapshot.observed_at);
        if !eval.triggered() {
            return Ok(None);
        }
        let (Some(stats), Some(threshold)) = (eval.stats, eval.threshold) else {
            return Ok(None);
        };
        Ok(Some(DipSignal {
            z_score: eval.z_score,
            order: self.buy_order(snapshot),
            snapshot: snapshot.clone(),
            stats,
            threshold,
            sales_in_window: eval.sales_in_window,
        }))
    }

    pub fn record_baseline_price(&mut self, snapshot: &PriceSnapshot) {
        if snapshot.price.0 <= 0 {
            return;
        }
        let series = self.prices.entry(self.key(snapshot)).or_default();
        let pos = series.partition_point(|(t, _)| *t <= snapshot.observed_at);
        series.insert(pos, (snapshot.observed_at, snapshot.price.0 as f64));
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        let price_from = now - Duration::days(self.config.lookback_days);
        for series in self.prices.values_mut() {
            let cut = series.partition_point(|(t, _)| *t < price_from);
            series.drain(..cut);
        }
        let sales_from = now - Duration::days(self.config.volume_history_days());
        for records in self.sales.values_mut() {
            let cut = records.partition_point(|r| r.at <= sales_from);
            records.drain(..cut);
        }
    }

    fn buy_order(&self, snapshot: &PriceSnapshot) -> Order {
        Order {
            id: order_id(
                "dip-buy",
                &[
                    platform_slug(snapshot.platform),
                    &snapshot.item.market_hash_name,
                ],
                snapshot.float_bucket,
                snapshot.observed_at,
            ),
            side: OrderSide::Buy,
            platform: snapshot.platform,
            item: snapshot.item.clone(),
            float_bucket: snapshot.float_bucket,
            quantity: self.config.quantity,
            limit_price: Money(snapshot.price.0),
            submitted_at: snapshot.observed_at,
        }
    }
}

/// Batch helper for replays: applies all `events` and `sales`, then observes `quotes` in
/// chronological order. Invalid snapshots are skipped.
pub fn evaluate_dip(
    quotes: &[PriceSnapshot],
    events: &[MarketEvent],
    sales: &[Sale],
    config: &DipConfig,
) -> Result<Vec<DipSignal>> {
    let mut detector = DipDetector::new(config.clone())?;
    for event in events {
        detector.apply_event(event);
    }
    for sale in sales {
        detector.record_sale(sale);
    }
    let mut ordered: Vec<&PriceSnapshot> = quotes.iter().collect();
    ordered.sort_by_key(|q| q.observed_at);
    let mut signals = Vec::new();
    for quote in ordered {
        match detector.observe(quote) {
            Ok(Some(signal)) => signals.push(signal),
            Ok(None) => {}
            Err(err) => tracing::debug!(error = %err, "skipping dip snapshot"),
        }
    }
    Ok(signals)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use cs2_arb_core::WearTier;

    use super::*;

    #[test]
    fn monthly_update_window_opens_on_the_first_thursday() {
        let window = MonthlyUpdateWindow {
            open_utc_hour: 18,
            window_hours: 72,
        };
        let at = |d, h| Utc.with_ymd_and_hms(2026, 12, d, h, 0, 0).unwrap();
        assert!(!window.covers(at(3, 17)));
        assert!(window.covers(at(3, 18)));
        assert!(window.covers(at(6, 17)));
        assert!(!window.covers(at(6, 18)));
        // September 2026's window (opened on the 3rd) still covers October 1 before 18:00.
        let long = MonthlyUpdateWindow {
            open_utc_hour: 18,
            window_hours: 24 * 28,
        };
        assert!(long.covers(Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()));
        // January 2027 starts on a Friday, so its first Thursday is the 7th.
        assert!(!window.covers(Utc.with_ymd_and_hms(2027, 1, 7, 17, 0, 0).unwrap()));
        assert!(window.covers(Utc.with_ymd_and_hms(2027, 1, 7, 18, 0, 0).unwrap()));
    }

    #[test]
    fn sales_seed_the_baseline_when_enabled() {
        let item = ItemId {
            market_hash_name: "Alien Red".into(),
            wear_tier: WearTier::NotApplicable,
        };
        let sale = Sale {
            id: "s1".into(),
            platform: Platform::DMarket,
            item: item.clone(),
            price: Money(10_000),
            float_value: None,
            sold_at: t0(),
            verified: true,
        };
        let quote = PriceSnapshot {
            platform: Platform::DMarket,
            item,
            float_bucket: None,
            price: Money(9_000),
            observed_at: t0() + Duration::hours(1),
        };
        for (enabled, prior) in [(false, 0), (true, 1)] {
            let mut detector = DipDetector::new(DipConfig {
                baseline_from_sales: enabled,
                ..DipConfig::default()
            })
            .unwrap();
            detector.record_sale(&sale);
            detector.record_sale(&sale);
            assert_eq!(
                detector
                    .prices
                    .get(&detector.key(&quote))
                    .map_or(0, Vec::len),
                prior
            );
        }
    }

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 1, 12, 0, 0).unwrap()
    }

    fn item() -> ItemId {
        ItemId {
            market_hash_name: "AK-47 | Redline (Field-Tested)".into(),
            wear_tier: WearTier::FieldTested,
        }
    }

    fn snap(day: i64, price: i64) -> PriceSnapshot {
        PriceSnapshot {
            platform: Platform::DMarket,
            item: item(),
            float_bucket: Some(FloatBucket::FieldTestedLow),
            price: Money(price),
            observed_at: t0() + Duration::days(day),
        }
    }

    fn sale(n: usize, at: DateTime<Utc>) -> Sale {
        Sale {
            id: format!("s{n}"),
            platform: Platform::Skinport,
            item: item(),
            price: Money(3000),
            float_value: Some(0.2),
            sold_at: at,
            verified: n.is_multiple_of(2),
        }
    }

    fn panic_window(open_day: i64, close_day: i64) -> [MarketEvent; 2] {
        [
            MarketEvent::PanicWindowOpened {
                branch: "public".into(),
                opened_at: t0() + Duration::days(open_day),
            },
            MarketEvent::PanicWindowClosed {
                branch: "public".into(),
                closed_at: t0() + Duration::days(close_day),
            },
        ]
    }

    /// 30 days alternating 2900/3100 (mean 3000, sample sd ~101.7), then a dip on day 30.
    fn baseline() -> Vec<PriceSnapshot> {
        (0..30)
            .map(|d| snap(d, if d % 2 == 0 { 2900 } else { 3100 }))
            .collect()
    }

    fn liquid_sales(at: DateTime<Utc>, n: usize) -> Vec<Sale> {
        (0..n)
            .map(|i| Sale {
                platform: Platform::DMarket,
                verified: true,
                ..sale(i, at - Duration::hours(i as i64 + 1))
            })
            .chain(std::iter::once(Sale {
                platform: Platform::DMarket,
                verified: true,
                ..sale(100, at - Duration::days(8))
            }))
            .collect()
    }

    #[test]
    fn rolling_stats_matches_hand_computation() {
        let s = rolling_stats(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]).unwrap();
        assert_eq!(s.count, 8);
        assert!((s.mean - 5.0).abs() < 1e-12);
        // Sample variance = 32 / 7.
        assert!((s.std_dev - (32.0f64 / 7.0).sqrt()).abs() < 1e-12);
        assert!((s.lower_band(2.0) - (5.0 - 2.0 * s.std_dev)).abs() < 1e-12);
        assert!(rolling_stats(&[1.0]).is_none());
        assert_eq!(rolling_stats(&[3.0, 3.0]).unwrap().z_score(1.0), None);
    }

    #[test]
    fn simultaneous_dip_buckets_produce_distinct_order_ids() {
        let detector = DipDetector::new(DipConfig::default()).unwrap();
        let mut low = snap(30, 2000);
        low.float_bucket = Some(FloatBucket::FieldTestedLow);
        let mut high = low.clone();
        high.float_bucket = Some(FloatBucket::FieldTestedHigh);
        assert_ne!(detector.buy_order(&low).id, detector.buy_order(&high).id);
    }

    #[test]
    fn triggers_only_below_two_sigma_with_liquidity_and_window() {
        let dip_day = t0() + Duration::days(30);
        let events = panic_window(29, 31);
        let sales = liquid_sales(dip_day, 10);
        let stats = rolling_stats(
            &baseline()
                .iter()
                .map(|s| s.price.0 as f64)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let band = stats.lower_band(2.0); // ~2796.6
        assert!(band > 2796.0 && band < 2797.0, "band {band}");

        // Just above the band: no trigger.
        let mut quotes = baseline();
        quotes.push(snap(30, 2797));
        assert!(
            evaluate_dip(&quotes, &events, &sales, &DipConfig::default())
                .unwrap()
                .is_empty()
        );

        // Just below the band: trigger.
        let mut quotes = baseline();
        quotes.push(snap(30, 2796));
        let signals = evaluate_dip(&quotes, &events, &sales, &DipConfig::default()).unwrap();
        assert_eq!(signals.len(), 1);
        let sig = &signals[0];
        assert_eq!(sig.stats.count, 30);
        assert!((sig.stats.mean - 3000.0).abs() < 1e-9);
        assert!((sig.threshold - band).abs() < 1e-9);
        assert!(sig.z_score.unwrap() < -2.0);
        assert_eq!(sig.sales_in_window, 10);
        assert_eq!(sig.order.side, OrderSide::Buy);
        assert_eq!(sig.order.platform, Platform::DMarket);
        assert_eq!(sig.order.limit_price, Money(2796));
        assert_eq!(sig.order.submitted_at, dip_day);

        // Illiquid (9 sales): no trigger.
        let few = liquid_sales(dip_day, 9);
        assert!(evaluate_dip(&quotes, &events, &few, &DipConfig::default())
            .unwrap()
            .is_empty());

        // No active window: no trigger (window closed before the dip).
        let closed = panic_window(10, 20);
        assert!(
            evaluate_dip(&quotes, &closed, &sales, &DipConfig::default())
                .unwrap()
                .is_empty()
        );
        assert!(evaluate_dip(&quotes, &[], &sales, &DipConfig::default())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn liquidity_counts_trailing_seven_days_and_verified_filter() {
        let mut det = DipDetector::new(DipConfig {
            require_verified_sales: false,
            ..DipConfig::default()
        })
        .unwrap();
        let at = t0() + Duration::days(30);
        for i in 0..10 {
            det.record_sale(&sale(i, at - Duration::days(1)));
        }
        det.record_sale(&sale(0, at - Duration::days(1))); // duplicate id ignored
        det.record_sale(&sale(100, at - Duration::days(8))); // outside window
        det.record_sale(&sale(101, at + Duration::hours(1))); // future
        assert_eq!(det.sales_in_window(&item(), at), 10);
        assert_eq!(det.sales_in_window(&item(), at - Duration::days(7)), 1);

        let mut det = DipDetector::new(DipConfig {
            require_verified_sales: true,
            ..DipConfig::default()
        })
        .unwrap();
        for i in 0..10 {
            det.record_sale(&sale(i, at - Duration::days(1)));
        }
        assert_eq!(det.sales_in_window(&item(), at), 5);
    }

    #[test]
    fn dip_requires_same_venue_volume_surge_and_rejects_excessive_drop() {
        let mut det = DipDetector::new(DipConfig {
            lookback_days: 14,
            liquidity_window_days: 7,
            ..DipConfig::default()
        })
        .unwrap();
        for day in 16..30 {
            det.observe(&snap(day, 3000)).unwrap();
        }
        for event in panic_window(29, 31) {
            det.apply_event(&event);
        }
        let quote = snap(30, 3000);
        let at = quote.observed_at;
        assert!(!det.evaluate(&quote).unwrap().triggered());

        for i in 0..16 {
            det.record_sale(&Sale {
                platform: quote.platform,
                verified: true,
                ..sale(100 + i, at - Duration::days(7))
            });
        }
        let recent = liquid_sales(at, 12);
        det.record_sales(&recent[..11]);
        det.record_sale(&Sale {
            platform: Platform::CsFloat,
            ..recent[11].clone()
        });
        let eval = det.evaluate(&quote).unwrap();
        assert_eq!(eval.baseline_volume, 8.0);
        assert_eq!(eval.sales_in_window, 11);
        assert!(!eval.triggered());
        det.record_sale(&recent[11]);
        assert!(det.evaluate(&quote).unwrap().triggered()); // exact price and volume boundaries
        assert!(!det.evaluate(&snap(30, 2099)).unwrap().triggered());
        assert!(det.evaluate(&snap(30, 2100)).unwrap().triggered());
    }

    #[test]
    fn baseline_excludes_old_and_current_observations() {
        let mut det = DipDetector::new(DipConfig {
            min_sales_in_window: 0,
            ..DipConfig::default()
        })
        .unwrap();
        // Very old high prices outside the 30-day window must not inflate the mean.
        for d in 0..5 {
            det.observe(&snap(d, 10_000)).unwrap();
        }
        for d in 40..70 {
            det.observe(&snap(d, if d % 2 == 0 { 2900 } else { 3100 }))
                .unwrap();
        }
        let eval = det.evaluate(&snap(70, 2000)).unwrap();
        let stats = eval.stats.unwrap();
        assert_eq!(stats.count, 30);
        assert!((stats.mean - 3000.0).abs() < 1e-9);
        assert!(eval.below_band && !eval.liquid && eval.enough_samples);
        assert!(!eval.window_active);
        assert!(!eval.triggered());
    }

    #[test]
    fn requires_min_samples() {
        let mut det = DipDetector::new(DipConfig {
            min_sales_in_window: 0,
            ..DipConfig::default()
        })
        .unwrap();
        for e in panic_window(0, 100) {
            det.apply_event(&e);
        }
        for d in 0..9 {
            det.observe(&snap(d, if d % 2 == 0 { 2900 } else { 3100 }))
                .unwrap();
        }
        assert!(det.observe(&snap(9, 1000)).unwrap().is_none());
        // Day 9's 1000 is now part of the baseline; a later deeper dip still needs 2 sigma.
        let eval = det.evaluate(&snap(10, 1)).unwrap();
        assert!(eval.enough_samples);
    }

    #[test]
    fn event_windows_from_panic_and_branch_updates() {
        let mut w = EventWindows::new(&DipConfig::default());
        let [open, close] = panic_window(1, 3);
        w.apply(&open);
        assert!(
            w.is_active(t0() + Duration::days(10)),
            "open-ended until closed"
        );
        w.apply(&close);
        assert!(!w.is_active(t0()));
        assert!(w.is_active(t0() + Duration::days(1)));
        assert!(w.is_active(t0() + Duration::days(2)));
        assert!(!w.is_active(t0() + Duration::days(3)));

        let update = MarketEvent::BranchUpdated {
            app_id: cs2_arb_core::CS2_APP_ID,
            branch: "public".into(),
            change_number: 1,
            observed_at: t0() + Duration::days(20),
        };
        w.apply(&update);
        assert!(
            !w.is_active(t0() + Duration::days(20)),
            "disabled by default"
        );

        let mut w = EventWindows::new(&DipConfig {
            branch_update_window_hours: Some(24),
            branches: Some(vec!["public".into()]),
            ..DipConfig::default()
        });
        w.apply(&update);
        assert!(w.is_active(t0() + Duration::days(20) + Duration::hours(23)));
        assert!(!w.is_active(t0() + Duration::days(21)));
        w.apply(&MarketEvent::PanicWindowOpened {
            branch: "staging".into(),
            opened_at: t0(),
        });
        assert!(!w.is_active(t0() + Duration::days(1)), "branch not allowed");
        w.prune(t0() + Duration::days(30));
        assert!(!w.is_active(t0() + Duration::days(20)));
    }

    #[test]
    fn fixture_dip_inside_panic_window_triggers() {
        let quotes: Vec<PriceSnapshot> =
            serde_json::from_str(include_str!("../../../data/fixtures/price_snapshots.json"))
                .unwrap();
        let events: Vec<MarketEvent> =
            serde_json::from_str(include_str!("../../../data/fixtures/market_events.json"))
                .unwrap();
        let (
            MarketEvent::PanicWindowOpened { opened_at, .. },
            MarketEvent::PanicWindowClosed { closed_at, .. },
        ) = (&events[1], &events[2])
        else {
            panic!("fixture layout");
        };
        let sales = liquid_sales(*opened_at, 10);
        let signals = evaluate_dip(&quotes, &events, &sales, &DipConfig::default()).unwrap();
        assert!(signals
            .iter()
            .any(|s| s.snapshot.platform == Platform::DMarket
                && s.snapshot.item.market_hash_name == "AK-47 | Redline (Field-Tested)"));
        assert!(signals
            .iter()
            .all(|s| (*opened_at..*closed_at).contains(&s.snapshot.observed_at)));
        // With the liquidity gate at its default and no sales, nothing triggers.
        assert!(evaluate_dip(&quotes, &events, &[], &DipConfig::default())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn config_validation() {
        assert!(DipDetector::new(DipConfig {
            min_samples: 1,
            ..DipConfig::default()
        })
        .is_err());
        let c: DipConfig =
            toml::from_str("k_sigma = 2.5\nbranch_update_window_hours = 48").unwrap();
        assert_eq!(c.k_sigma, 2.5);
        assert_eq!(c.lookback_days, 30);
        assert_eq!(c.branch_update_window_hours, Some(48));
    }
    /// Twenty days alternating 9_900 / 10_100, plus a polling burst of 50 sticker-craft
    /// prints at 30_000 on day 10.
    fn outlier_history(detector: &mut DipDetector) {
        for day in 1..=20 {
            detector.record_baseline_price(&snap(day, if day % 2 == 1 { 9_900 } else { 10_100 }));
        }
        for minute in 0..50 {
            let mut burst = snap(10, 30_000);
            burst.observed_at += Duration::minutes(minute + 1);
            detector.record_baseline_price(&burst);
        }
    }

    #[test]
    fn robust_log_baseline_sees_a_dip_that_outliers_hide_from_the_raw_baseline() {
        let probe = snap(21, 9_300);
        let mut raw = DipDetector::new(DipConfig::default()).unwrap();
        outlier_history(&mut raw);
        let raw_eval = raw.evaluate(&probe).unwrap();
        // 50 of 70 raw points are the burst, so the "mean" is ~24_000 and 9_300 looks
        // ordinary: sigma is so wide the band sits far below any real price.
        assert!(raw_eval.stats.unwrap().mean > 20_000.0);
        assert!(!raw_eval.below_band);

        let mut robust = DipDetector::new(DipConfig {
            baseline: DipBaseline::RobustLog,
            ..DipConfig::default()
        })
        .unwrap();
        outlier_history(&mut robust);
        let eval = robust.evaluate(&probe).unwrap();
        let stats = eval.stats.unwrap();
        // One median per day: the burst is one day of twenty, the baseline stays ~10_000.
        assert_eq!(stats.count, 20);
        assert!((stats.mean - 10_000.0).abs() < 1.0, "{stats:?}");
        // sigma = 1.4826 * ~0.01 log units, so the 2-sigma band is ~9_707.
        let threshold = eval.threshold.unwrap();
        assert!((9_690.0..9_720.0).contains(&threshold), "{threshold}");
        assert!(eval.below_band && eval.within_max_drop && eval.enough_samples);
        assert!(eval.z_score.unwrap() < -2.0);
    }

    #[test]
    fn robust_log_baseline_needs_days_and_dispersion() {
        let config = DipConfig {
            baseline: DipBaseline::RobustLog,
            ..DipConfig::default()
        };
        // Fifty observations on two days are two samples, not fifty.
        let mut sparse = DipDetector::new(config.clone()).unwrap();
        for minute in 0..50 {
            let mut point = snap(minute % 2, 10_000 + minute);
            point.observed_at += Duration::minutes(minute);
            sparse.record_baseline_price(&point);
        }
        assert!(!sparse.evaluate(&snap(3, 5_000)).unwrap().enough_samples);

        // A flat history has no dispersion to judge a move against, so nothing signals.
        let mut flat = DipDetector::new(config).unwrap();
        for day in 1..=20 {
            flat.record_baseline_price(&snap(day, 10_000));
        }
        let eval = flat.evaluate(&snap(21, 9_000)).unwrap();
        assert_eq!(eval.threshold, None);
        assert!(!eval.below_band);
    }

    #[test]
    fn baseline_deserializes_from_snake_case() {
        let config: DipConfig = toml::from_str("baseline = \"robust_log\"").unwrap();
        assert_eq!(config.baseline, DipBaseline::RobustLog);
        assert!(toml::from_str::<DipConfig>("baseline = \"mean\"").is_err());
    }
}
