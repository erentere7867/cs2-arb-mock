use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use cs2_arb_core::{
    Error, FeeSchedule, FeeSchedules, Fill, FloatBucket, ItemId, Listing, ManualClock, Money,
    Order, OrderSide, Platform, Position, PriceSnapshot, Result, Sale, SimulationMode,
};
use cs2_arb_sim::venues::VenueTradeHold;
use cs2_arb_sim::wear::{order_matches_float, quote_bucket};
use cs2_arb_sim::{MockExecutor, SimConfig};
use cs2_arb_strategy::executor::execute_with_risk;
use cs2_arb_strategy::regime::MarketRegime;
use cs2_arb_strategy::{
    evaluate_spread, evaluate_spread_with_holds, median_cents, quantile_cents,
    spread_breakdown_with_hold, DipConfig, DipDetector, KillSwitch, RiskLimits, RiskManager,
    SpreadBreakdown, SpreadConfig, SubmitError,
};

use crate::strategies::DipLiquidations;
use crate::{FillModel, FillOutcome, MarketView, QuoteKey, StrategyAdapter};

type PositionKey = (ItemId, Option<FloatBucket>);
type BookKey = (Platform, ItemId);
type Books = HashMap<BookKey, Vec<Listing>>;

/// Observations and individual sales used for simulated liquidity and fills.
#[derive(Default)]
pub struct MarketDepth {
    frames: BTreeMap<DateTime<Utc>, Books>,
    replaced_books: BTreeMap<DateTime<Utc>, HashSet<BookKey>>,
    sales: Vec<Sale>,
}

impl MarketDepth {
    pub fn replace_listings(
        &mut self,
        at: DateTime<Utc>,
        platform: Platform,
        item: ItemId,
        listings: Vec<Listing>,
    ) {
        self.replaced_books
            .entry(at)
            .or_default()
            .insert((platform, item.clone()));
        self.frames
            .entry(at)
            .or_default()
            .insert((platform, item), listings);
    }

    pub fn add_sales(&mut self, sales: impl IntoIterator<Item = Sale>) {
        self.sales.extend(sales);
    }

    pub fn sales(&self) -> &[Sale] {
        &self.sales
    }

    /// Convert historical quotes into one-unit mock listings. A quote is not a sale.
    /// Recorded quotes carry no venue listing id, so an ask that reappears at the
    /// same venue, item, float bucket and price counts as the same listing: once a
    /// simulated fill takes it, a later refresh of that ask cannot fill again.
    pub fn from_snapshots(snapshots: &[PriceSnapshot]) -> Self {
        let mut depth = Self::default();
        for quote in snapshots {
            depth
                .frames
                .entry(quote.observed_at)
                .or_default()
                .entry((quote.platform, quote.item.clone()))
                .or_default()
                .push(Listing {
                    id: format!(
                        "quote-{:?}-{}-{:?}-{:?}-{}",
                        quote.platform,
                        quote.item.market_hash_name,
                        quote.item.wear_tier,
                        quote.float_bucket,
                        quote.price.0
                    ),
                    platform: quote.platform,
                    item: quote.item.clone(),
                    price: quote.price,
                    quantity: 1,
                    float_value: midpoint(quote.float_bucket),
                    observed_at: quote.observed_at,
                    trade_locked_until: None,
                });
        }
        depth
    }

    /// Separate deterministic mock tape for the bundled fixture scenario only.
    /// The verified flag means a modeled settled sale, not a real marketplace record.
    pub fn add_bundled_mock_sales(&mut self, snapshots: &[PriceSnapshot]) {
        self.add_sales(snapshots.iter().enumerate().flat_map(|(index, quote)| {
            (1..=10).map(move |n| Sale {
                id: format!("fixture-sale-{index}-{n}"),
                platform: quote.platform,
                item: quote.item.clone(),
                price: quote.price,
                float_value: midpoint(quote.float_bucket),
                sold_at: quote.observed_at + Duration::hours(n),
                verified: true,
            })
        }));
    }
}

fn midpoint(bucket: Option<FloatBucket>) -> Option<f64> {
    bucket.map(|bucket| {
        let (low, high) = bucket.float_bounds();
        (low + high) / 2.0
    })
}

struct Session {
    clock: Arc<ManualClock>,
    executor: MockExecutor,
    risk: RiskManager,
}

/// Historical adapter for the real mock executor. Each strategy gets its own
/// portfolio and risk ledger; each fill reported is a fill from MockExecutor.
pub struct SimFillModel<'a> {
    depth: &'a MarketDepth,
    fees: FeeSchedules,
    risk_limits: RiskLimits,
    kill_switch: KillSwitch,
    sessions: RefCell<HashMap<String, Session>>,
    venue_accounts: Option<cs2_arb_sim::venues::VenueAccounts>,
    active_platforms: Option<Vec<Platform>>,
    sim_config: SimConfig,
}

impl<'a> SimFillModel<'a> {
    pub fn new(
        depth: &'a MarketDepth,
        fees: FeeSchedules,
        risk_limits: RiskLimits,
        kill_switch: KillSwitch,
    ) -> Self {
        Self {
            depth,
            fees,
            risk_limits,
            kill_switch,
            sessions: RefCell::default(),
            venue_accounts: None,
            active_platforms: None,
            sim_config: SimConfig::default(),
        }
    }

    pub fn with_venue_accounts(mut self, accounts: cs2_arb_sim::venues::VenueAccounts) -> Self {
        self.venue_accounts = Some(accounts);
        self
    }

    pub fn with_sim_config(mut self, config: SimConfig) -> Self {
        self.sim_config = config;
        self
    }

    pub fn with_active_platforms(mut self, platforms: Vec<Platform>) -> Self {
        self.active_platforms = Some(platforms);
        self
    }
}

impl FillModel for SimFillModel<'_> {
    fn schedule_fill(&self, strategy: &str, now: DateTime<Utc>) -> DateTime<Utc> {
        self.sessions
            .borrow_mut()
            .get_mut(strategy)
            .expect("strategy prepared")
            .executor
            .sample_fill_time(now)
    }

    fn venue_trade_holds(&self) -> Option<Vec<VenueTradeHold>> {
        self.venue_accounts.as_ref().map(|accounts| {
            accounts.trade_holds_for(self.active_platforms.as_deref().unwrap_or(&Platform::ALL))
        })
    }

    fn preview_fill(&self, strategy: &str, order: &Order) -> Option<(Money, u32)> {
        self.sessions
            .borrow()
            .get(strategy)?
            .executor
            .preview_fill(order)
            .ok()
    }

    fn venue_balances(&self, strategy: &str) -> Result<Vec<cs2_arb_sim::venues::VenueBalance>> {
        self.sessions.borrow().get(strategy).map_or_else(
            || {
                self.venue_accounts
                    .as_ref()
                    .map_or_else(|| Ok(Vec::new()), |a| a.balances())
            },
            |session| session.executor.portfolio().venue_balances(),
        )
    }

    fn available_cash(&self, strategy: &str, platform: Platform) -> Option<Money> {
        self.sessions
            .borrow()
            .get(strategy)
            .and_then(|session| session.executor.portfolio().available_on(platform))
    }

    fn transfer_fees_paid(&self, strategy: &str) -> Money {
        self.sessions.borrow().get(strategy).map_or_else(
            || {
                self.venue_accounts.as_ref().map_or(
                    Money(0),
                    cs2_arb_sim::venues::VenueAccounts::transfer_fees_paid,
                )
            },
            |session| session.executor.portfolio().transfer_fees_paid(),
        )
    }

    fn add_quote_update_times(&self, times: &mut BTreeSet<DateTime<Utc>>) {
        times.extend(self.depth.replaced_books.keys().copied());
    }

    fn invalidate_quotes(&self, at: DateTime<Utc>, quotes: &mut HashMap<QuoteKey, PriceSnapshot>) {
        if let Some(books) = self.depth.replaced_books.get(&at) {
            quotes.retain(|key, _| !books.contains(&(key.platform, key.item.clone())));
        }
    }

    fn prepare_run(&self) {
        self.sessions.borrow_mut().clear();
    }

    fn prepare_step(&self, strategy: &str, view: &MarketView<'_>) -> Result<()> {
        let mut sessions = self.sessions.borrow_mut();
        if !sessions.contains_key(strategy) {
            let clock = Arc::new(ManualClock::new(view.now));
            let mut executor = MockExecutor::new(
                SimulationMode,
                self.sim_config.clone(),
                &self.fees,
                clock.clone(),
                730,
            )?
            .with_order_fees(self.fees.clone())
            .with_replay_scheduling();
            if let Some(accounts) = &self.venue_accounts {
                executor.set_venue_accounts(accounts.clone());
            }
            executor
                .book_mut()
                .record_sales(self.depth.sales.iter().cloned());
            sessions.insert(
                strategy.to_owned(),
                Session {
                    clock,
                    executor,
                    risk: RiskManager::new(self.risk_limits.clone(), self.kill_switch.clone())?,
                },
            );
        }
        let session = sessions.get_mut(strategy).expect("session initialized");
        session.clock.set(view.now);
        session.executor.advance_venue_accounts(view.now)?;
        if let Some(books) = self.depth.frames.get(&view.now) {
            for ((platform, item), listings) in books {
                session
                    .executor
                    .book_mut()
                    .replace_listings(*platform, item, listings.clone());
            }
        }
        let unrealized = marked_unrealized(view, session.executor.portfolio().positions())?;
        session.risk.set_unrealized_pnl(unrealized, view.now);
        Ok(())
    }

    fn after_fill(&self, strategy: &str, view: &MarketView<'_>, fill: &Fill) -> Result<()> {
        let mut sessions = self.sessions.borrow_mut();
        let session = sessions
            .get_mut(strategy)
            .ok_or_else(|| Error::InvalidData("simulator step was not prepared".into()))?;
        let portfolio = session.executor.portfolio();
        let entry = portfolio
            .ledger()
            .last()
            .filter(|entry| entry.order_id == fill.order.id)
            .ok_or_else(|| Error::InvalidData("missing simulator ledger entry for fill".into()))?;
        let released_cost = match fill.order.side {
            OrderSide::Buy => Money(0),
            OrderSide::Sell => entry.cost_basis_released.ok_or_else(|| {
                Error::InvalidData("missing simulator cost basis for sell".into())
            })?,
        };
        let unrealized = marked_unrealized(view, portfolio.positions())?;
        session
            .risk
            .record_marked_fill(fill, unrealized, released_cost)?;
        Ok(())
    }

    fn filled_listing_ids(&self, strategy: &str, fill: &Fill) -> Vec<String> {
        self.sessions
            .borrow()
            .get(strategy)
            .and_then(|session| session.executor.portfolio().ledger().last())
            .filter(|entry| entry.order_id == fill.order.id)
            .into_iter()
            .flat_map(|entry| &entry.listings)
            .filter(|(id, _)| !id.starts_with("quote-"))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn fill(
        &self,
        _: &Order,
        _: &PriceSnapshot,
        _: FeeSchedule,
        _: DateTime<Utc>,
    ) -> Result<FillOutcome> {
        Err(Error::InvalidData(
            "simulator requires a replay strategy and prepared step".into(),
        ))
    }

    fn fill_for(
        &self,
        strategy: &str,
        order: &Order,
        _: &PriceSnapshot,
        _: FeeSchedule,
        now: DateTime<Utc>,
    ) -> Result<FillOutcome> {
        let mut sessions = self.sessions.borrow_mut();
        let Session { executor, risk, .. } = sessions
            .get_mut(strategy)
            .ok_or_else(|| Error::InvalidData("simulator step was not prepared".into()))?;
        match execute_with_risk(risk, executor, order.clone(), now) {
            Ok(fill) => Ok(FillOutcome::Filled(fill)),
            Err(SubmitError::Accounting(err)) => Err(err),
            Err(err) => Ok(FillOutcome::Rejected(err.to_string())),
        }
    }

    fn locked_until(&self, fill: &Fill) -> DateTime<Utc> {
        if let Some(unlock) = self.venue_accounts.as_ref().and_then(|accounts| {
            accounts
                .trade_unlock(fill.order.platform, fill.filled_at)
                .ok()
        }) {
            return unlock;
        }
        fill.filled_at + cs2_arb_sim::valve_trade_hold()
    }
}

fn marked_unrealized(view: &MarketView<'_>, positions: &[Position]) -> Result<Money> {
    positions.iter().try_fold(Money(0), |total, position| {
        if let Some((_, _, value)) =
            view.best_exit(&position.item, position.float_bucket, position.quantity)?
        {
            total.checked_add(value.checked_sub(position.cost_basis)?)
        } else {
            Ok(total)
        }
    })
}

/// Days of verified sales on the sell venue that value a spread exit, the minimum count, and
/// the quantile taken: the same 7-day lookback, cross-venue sample floor and 25th percentile
/// the peg bid uses for its exits.
const SPREAD_EXIT_LOOKBACK_DAYS: i64 = 7;
const SPREAD_EXIT_MIN_SALES: usize = 15;
const SPREAD_EXIT_SALES_QUANTILE: f64 = 0.25;

pub struct SpreadAdapter {
    config: SpreadConfig,
    targets: HashMap<PositionKey, (Platform, DateTime<Utc>)>,
    pending: HashMap<String, SpreadBreakdown>,
    sales: Vec<Sale>,
}

impl SpreadAdapter {
    pub fn new(config: SpreadConfig) -> Self {
        Self {
            config,
            targets: HashMap::new(),
            pending: HashMap::new(),
            sales: Vec::new(),
        }
    }

    /// Verified sales that value each exit. Without them no spread opens: an ask on another
    /// venue is not evidence that the item sells there.
    pub fn with_sales(mut self, sales: &[Sale]) -> Self {
        let mut seen = HashSet::new();
        self.sales = sales
            .iter()
            .filter(|sale| sale.verified && sale.price.0 > 0)
            .filter(|sale| seen.insert((sale.platform, sale.id.clone())))
            .cloned()
            .collect();
        self
    }

    /// 25th percentile of the sell venue's verified sales over the lookback, or `None` with
    /// fewer than [`SPREAD_EXIT_MIN_SALES`]. Only wear-comparable sales count, under the
    /// executor's strict default (a tier-only position counts only float-less sales), so a
    /// valued exit is one the sell gate also sees as liquid.
    fn sales_exit_value(
        &self,
        platform: Platform,
        item: &ItemId,
        float_bucket: Option<FloatBucket>,
        now: DateTime<Utc>,
    ) -> Option<Money> {
        let cutoff = now - Duration::days(SPREAD_EXIT_LOOKBACK_DAYS);
        let mut prices: Vec<i64> = self
            .sales
            .iter()
            .filter(|sale| {
                sale.platform == platform
                    && &sale.item == item
                    && sale.sold_at > cutoff
                    && sale.sold_at <= now
                    && order_matches_float(
                        item.wear_tier,
                        float_bucket,
                        sale.item.wear_tier,
                        sale.float_value,
                        false,
                    )
            })
            .map(|sale| sale.price.0)
            .collect();
        (prices.len() >= SPREAD_EXIT_MIN_SALES)
            .then(|| quantile_cents(&mut prices, SPREAD_EXIT_SALES_QUANTILE))
    }

    pub fn validate_holds(
        config: &SpreadConfig,
        holds: &[cs2_arb_sim::venues::VenueTradeHold],
    ) -> Result<()> {
        for hold in holds {
            let duration = Duration::try_seconds(hold.seconds)
                .filter(|_| hold.seconds >= 0)
                .ok_or_else(|| {
                    Error::InvalidConfig(format!(
                        "{:?} venue hold must be nonnegative and representable",
                        hold.platform
                    ))
                })?;
            config.validate_venue_hold(hold.platform, duration)?;
        }
        Ok(())
    }
}

impl StrategyAdapter for SpreadAdapter {
    fn name(&self) -> &str {
        "spread"
    }

    fn validate(&self, fill_model: &dyn FillModel) -> Result<()> {
        if let Some(holds) = fill_model.venue_trade_holds() {
            Self::validate_holds(&self.config, &holds)
        } else {
            self.config.validate()
        }
    }

    fn on_step(&mut self, view: &MarketView<'_>) -> Result<Vec<Order>> {
        let mut occupied = occupied_keys(view.positions);
        self.targets.retain(|key, _| occupied.contains(key));
        let mut orders = Vec::new();
        for position in view.positions {
            let key = (position.item.clone(), position.float_bucket);
            if let Some(&(platform, not_before)) = self.targets.get(&key) {
                if view.now >= not_before && !position.is_trade_locked_at(view.now) {
                    if let Some(quote) =
                        view.latest_quote(platform, &position.item, position.float_bucket)
                    {
                        let price = quote.price.checked_sub(self.config.sell_undercut)?;
                        if price.0 > 0 {
                            if let Some((order, _)) =
                                profitable_exit(view, self.name(), position, quote, price)?
                            {
                                orders.push(order);
                            }
                        }
                    }
                }
            }
        }
        let venue_holds = view.venue_trade_holds();
        let hold = |platform| {
            venue_holds
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|hold| hold.platform == platform)
                .map(|hold| Duration::seconds(hold.seconds))
        };
        let quotes: Vec<_> = view
            .latest_quotes()
            .filter(|quote| venue_holds.is_none() || hold(quote.platform).is_some())
            .cloned()
            .collect();
        let mut executable = Vec::new();
        let candidates = if venue_holds.is_some() {
            evaluate_spread_with_holds(&quotes, view.fees, &self.config, view.now, hold)?
        } else {
            evaluate_spread(&quotes, view.fees, &self.config, view.now)?
        };
        for candidate in candidates {
            if !candidate.sell_platform.is_sell_venue() {
                continue;
            }
            let Some(exit_value) = self.sales_exit_value(
                candidate.sell_platform,
                &candidate.item,
                candidate.float_bucket,
                view.now,
            ) else {
                continue;
            };
            let Some(buy) = view.latest_quote(
                candidate.buy_platform,
                &candidate.item,
                candidate.float_bucket,
            ) else {
                continue;
            };
            let Some(sell) = view.latest_quote(
                candidate.sell_platform,
                &candidate.item,
                candidate.float_bucket,
            ) else {
                continue;
            };
            let sell_price = sell.price.min(exit_value);
            if sell_price <= self.config.sell_undercut {
                continue;
            }
            let order = candidate.buy_order(view.now);
            let actual = view.preview_fill(self.name(), &order);
            let (price, quantity) = actual.unwrap_or((buy.price, self.config.quantity));
            let config = SpreadConfig {
                quantity,
                ..self.config.clone()
            };
            let candidate = spread_breakdown_with_hold(
                &PriceSnapshot {
                    price,
                    ..buy.clone()
                },
                &PriceSnapshot {
                    price: sell_price,
                    ..sell.clone()
                },
                view.fees,
                &config,
                Some(candidate.hold),
            )?;
            let required = self
                .config
                .required_net_profit(candidate.buy_cost, candidate.hold)?
                .max(Money(0));
            if candidate.expected_net_profit > required {
                executable.push((actual.is_some(), candidate));
            }
        }
        executable.sort_by_key(|(can_fill, candidate)| {
            std::cmp::Reverse((*can_fill, candidate.expected_net_profit))
        });
        for (_, candidate) in executable {
            if view
                .available_cash(self.name(), candidate.buy_platform)
                .is_some_and(|cash| cash < candidate.buy_cost)
            {
                continue;
            }
            let key = (candidate.item.clone(), candidate.float_bucket);
            if occupied.insert(key) {
                let order = candidate.buy_order(view.now);
                self.pending.insert(order.id.clone(), candidate);
                orders.push(order);
            }
        }
        Ok(orders)
    }

    fn on_fill(&mut self, fill: &Fill) {
        if let Some(candidate) = self.pending.remove(&fill.order.id) {
            self.targets.insert(
                (fill.order.item.clone(), fill.order.float_bucket),
                (
                    candidate.sell_platform,
                    candidate.sell_not_before(fill.filled_at),
                ),
            );
        }
    }

    fn on_reject(&mut self, order: &Order, _reason: &str) {
        self.pending.remove(&order.id);
    }
}

pub struct DipAdapter {
    detector: DipDetector,
    liquidations: DipLiquidations,
    market_regime: Option<Arc<MarketRegime>>,
}

impl DipAdapter {
    pub fn new(config: DipConfig, depth: &MarketDepth) -> Result<Self> {
        let mut detector = DipDetector::new(config)?;
        detector.record_sales(depth.sales());
        Ok(Self {
            detector,
            liquidations: DipLiquidations::default(),
            market_regime: None,
        })
    }

    pub fn with_market_regime(mut self, regime: Arc<MarketRegime>) -> Self {
        self.market_regime = Some(regime);
        self
    }

    pub fn seed_daily_sale_prices(&mut self, sales: &[Sale], first_quote: DateTime<Utc>) {
        let first_day = first_quote.date_naive();
        let cutoff = first_quote - Duration::days(self.detector.config().lookback_days);
        let mut seen = HashSet::new();
        let mut daily: HashMap<_, Vec<_>> = HashMap::new();
        for sale in sales
            .iter()
            .filter(|sale| sale.verified && sale.price.0 > 0)
        {
            if sale.sold_at < cutoff || sale.sold_at.date_naive() >= first_day {
                continue;
            }
            let Ok(bucket) = quote_bucket(sale.item.wear_tier, sale.float_value) else {
                continue;
            };
            if seen.insert((sale.platform, &sale.id)) {
                daily
                    .entry((sale.sold_at.date_naive(), sale.platform, &sale.item, bucket))
                    .or_default()
                    .push(sale.price.0);
            }
        }
        for ((day, platform, item, float_bucket), mut prices) in daily {
            self.detector.record_baseline_price(&PriceSnapshot {
                platform,
                item: item.clone(),
                float_bucket,
                price: median_cents(&mut prices),
                observed_at: day.and_hms_opt(23, 59, 59).unwrap().and_utc(),
            });
        }
    }
}

impl StrategyAdapter for DipAdapter {
    fn name(&self) -> &str {
        "dip"
    }

    fn delayed_execution_rejection(
        &self,
        order: &Order,
        view: &MarketView<'_>,
    ) -> Option<&'static str> {
        (order.side == OrderSide::Buy
            && self
                .market_regime
                .as_ref()
                .is_some_and(|regime| !regime.at(view.now).allows(&order.item)))
        .then_some("market regime blocks this delayed dip buy")
    }

    fn on_step(&mut self, view: &MarketView<'_>) -> Result<Vec<Order>> {
        for event in view.new_events {
            self.detector.apply_event(event);
        }
        let mut occupied = occupied_keys(view.positions);
        let mut orders = Vec::new();
        let config = self.detector.config();
        self.liquidations.update(
            view,
            config.stop_loss_pct,
            Duration::days(config.max_hold_days),
        );
        for position in view
            .positions
            .iter()
            .filter(|p| !p.is_trade_locked_at(view.now))
        {
            let mut best = None;
            let liquidate = self.liquidations.contains(position);
            for quote in view.quotes_for(&position.item, position.float_bucket) {
                let Some((order, proceeds, profit)) =
                    executable_exit(view, self.name(), position, quote, quote.price)?
                else {
                    continue;
                };
                if liquidate {
                    if proceeds.0 <= 0 {
                        continue;
                    }
                } else if profit.0 <= 0 {
                    continue;
                }
                let better = |previous: &(Order, Money, Money)| {
                    if liquidate {
                        let current_unit = i128::from(proceeds.0) * i128::from(previous.0.quantity);
                        let previous_unit = i128::from(previous.1 .0) * i128::from(order.quantity);
                        (current_unit, order.quantity) > (previous_unit, previous.0.quantity)
                    } else {
                        profit > previous.2
                    }
                };
                if best.as_ref().is_none_or(better) {
                    best = Some((order, proceeds, profit));
                }
            }
            if let Some((order, _, _)) = best {
                orders.push(order);
            }
        }
        let regime = self.market_regime.as_ref().map(|model| model.at(view.now));
        for quote in view.batch {
            if let Some(signal) = self.detector.observe(quote)? {
                if regime
                    .as_ref()
                    .is_some_and(|state| !state.allows(&quote.item))
                {
                    continue;
                }
                let schedule = view.fees.get(quote.platform);
                let (price, quantity) = view
                    .preview_fill(self.name(), &signal.order)
                    .unwrap_or((quote.price, signal.order.quantity));
                let cost = schedule.buyer_order_total(price, quantity)?;
                if view
                    .available_cash(self.name(), quote.platform)
                    .is_some_and(|cash| cash < cost)
                {
                    continue;
                }
                let mean = PriceSnapshot {
                    price: Money(signal.stats.mean.floor() as i64),
                    ..quote.clone()
                };
                if view.seller_proceeds(&mean, quantity)? <= cost {
                    continue;
                }
                if occupied.insert((quote.item.clone(), quote.float_bucket)) {
                    orders.push(Order {
                        quantity,
                        ..signal.order
                    });
                }
            }
        }
        Ok(orders)
    }
}

fn profitable_exit(
    view: &MarketView<'_>,
    strategy: &str,
    position: &Position,
    quote: &PriceSnapshot,
    price: Money,
) -> Result<Option<(Order, Money)>> {
    Ok(executable_exit(view, strategy, position, quote, price)?
        .and_then(|(order, _, profit)| (profit.0 > 0).then_some((order, profit))))
}

fn executable_exit(
    view: &MarketView<'_>,
    strategy: &str,
    position: &Position,
    quote: &PriceSnapshot,
    price: Money,
) -> Result<Option<(Order, Money, Money)>> {
    if !view.quote_is_fresh(quote) || price.0 <= 0 {
        return Ok(None);
    }
    let mut order = exit_order(position, quote, price, view.now);
    let Some((price, quantity)) = view.preview_fill(strategy, &order) else {
        return Ok(None);
    };
    let released =
        i128::from(position.cost_basis.0) * i128::from(quantity) / i128::from(position.quantity);
    let proceeds = view
        .fees
        .get(quote.platform)
        .seller_order_proceeds(price, quantity)?;
    let profit = proceeds.checked_sub(Money(released as i64))?;
    order.quantity = quantity;
    Ok(Some((order, proceeds, profit)))
}

fn occupied_keys(positions: &[Position]) -> HashSet<PositionKey> {
    positions
        .iter()
        .map(|p| (p.item.clone(), p.float_bucket))
        .collect()
}

fn exit_order(
    position: &Position,
    quote: &PriceSnapshot,
    limit_price: Money,
    now: DateTime<Utc>,
) -> Order {
    debug_assert!(!position.is_trade_locked_at(now));
    Order {
        id: format!("exit-{}-{now}", position.id),
        side: OrderSide::Sell,
        platform: quote.platform,
        item: position.item.clone(),
        float_bucket: position.float_bucket,
        quantity: position.quantity,
        limit_price,
        submitted_at: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_dip_price_baseline_uses_completed_daily_verified_medians() {
        let now = DateTime::parse_from_rfc3339("2025-01-30T12:00:00Z")
            .unwrap()
            .to_utc();
        let item = ItemId {
            market_hash_name: "Redline".into(),
            wear_tier: cs2_arb_core::WearTier::FieldTested,
        };
        let quote = PriceSnapshot {
            platform: Platform::DMarket,
            item: item.clone(),
            float_bucket: Some(FloatBucket::FieldTestedLow),
            price: Money(750),
            observed_at: now,
        };
        let sales: Vec<_> = [
            (2, 900, true),
            (2, 1100, true),
            (1, 1000, true),
            (1, 3000, false),
            (0, 3000, true),
            (-1, 3000, true),
        ]
        .into_iter()
        .enumerate()
        .map(|(n, (days, price, verified))| Sale {
            id: n.to_string(),
            platform: quote.platform,
            item: item.clone(),
            price: Money(price),
            float_value: Some(0.2),
            sold_at: now - Duration::days(days),
            verified,
        })
        .collect();
        let mut adapter = DipAdapter::new(DipConfig::default(), &MarketDepth::default()).unwrap();
        adapter.seed_daily_sale_prices(&sales, now);
        let stats = adapter.detector.evaluate(&quote).unwrap().stats.unwrap();
        assert_eq!(stats.count, 2);
        assert_eq!(stats.mean, 1000.0);
        assert_eq!(stats.std_dev, 0.0);
    }
}
