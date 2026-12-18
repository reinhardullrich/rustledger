//! Price database for currency conversions.
//!
//! This module provides a price database that stores historical prices
//! and allows looking up prices for currency conversions.

use rustc_hash::FxHashMap as HashMap;
use rustledger_core::Number;
use rustledger_core::{Amount, Directive, NaiveDate, Price as PriceDirective};

/// A price entry.
///
/// Marked `#[non_exhaustive]` so future provenance/metadata fields can
/// be added without breaking downstream struct-literal construction.
/// Internal construction in this module isn't restricted.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PriceEntry {
    /// Date of the price.
    pub date: NaiveDate,
    /// Price amount.
    pub price: Number,
    /// Quote currency.
    pub currency: rustledger_core::Currency,
}

/// Database of currency prices.
///
/// Two structures with distinct jobs, mirroring Python beancount's
/// split between Price *directives* and the *price map* built from
/// them:
///
/// - `prices` — the raw store: every `Price` directive as declared
///   (user-written or plugin-inserted). Feeds the `#prices` BQL table
///   and `len()`. Never mirrored or deduplicated.
/// - `lookup` — the conversion index every price lookup reads, built
///   in date order with the last observation on a date winning. Both
///   directions of every pair are materialized, so lookups pick the
///   most recent rate *regardless of which direction it was written
///   in* (issue #1759 — an older direct rate must not shadow a newer
///   inverse one).
#[derive(Debug, Default)]
pub struct PriceDatabase {
    /// Prices indexed by base currency.
    /// Each base currency maps to a list of price entries sorted by date.
    prices: HashMap<rustledger_core::Currency, Vec<PriceEntry>>,
    /// Ledger order breaks ties between opposite directions on one date.
    raw_seq: Vec<RawPrice>,
    /// The conversion index: base → quote → date-sorted rates, one
    /// entry per observation, both directions of every pair present. Rebuilt
    /// by [`Self::sort_prices`].
    lookup: HashMap<
        rustledger_core::Currency,
        HashMap<rustledger_core::Currency, Vec<(NaiveDate, Option<Number>)>>,
    >,
}

/// One raw price observation in ledger order — input to the
/// conversion-index build.
#[derive(Debug, Clone)]
struct RawPrice {
    base: rustledger_core::Currency,
    quote: rustledger_core::Currency,
    date: NaiveDate,
    rate: Number,
}

/// The [`PriceDatabase`] → [`PriceOracle`](rustledger_returns::PriceOracle)
/// adapter returned by [`PriceDatabase::as_oracle`].
///
/// A pure pass-through to [`PriceDatabase::convert`] — the codebase's single
/// such adapter (the CLI's `report returns`, the component's `session.returns`,
/// and the shared `crate::returns` helpers all reach the returns engine through
/// it).
pub struct PriceDbOracle<'a>(&'a PriceDatabase);

impl rustledger_returns::PriceOracle for PriceDbOracle<'_> {
    fn convert(&self, amount: &Amount, to_currency: &str, date: NaiveDate) -> Option<Amount> {
        self.0.convert(amount, to_currency, date)
    }
}

impl PriceDatabase {
    /// Create a new empty price database.
    pub fn new() -> Self {
        Self {
            prices: HashMap::default(),
            raw_seq: Vec::new(),
            lookup: HashMap::default(),
        }
    }

    /// Build a price database from directives.
    ///
    /// Reads `Price` directives only — the user-written ones and any a
    /// plugin inserted (the `implicit_prices` plugin turns each priced
    /// posting into a `Price` directive). Like beancount's
    /// `build_price_map`, transaction postings are never read: a
    /// posting's `@` / `@@` price or cost feeds `convert()` / `value()`
    /// only when the ledger declares
    /// `plugin "beancount.plugins.implicit_prices"` (issue #3393, which
    /// removed the transaction-derived fallback added for #567 / #593).
    pub fn from_directives(directives: &[Directive]) -> Self {
        Self::from_prices(directives.iter())
    }

    /// Build a price database from the `Price` directives among
    /// `directives`, ignoring every other kind (see
    /// [`Self::from_directives`]).
    pub fn from_prices<'a>(directives: impl IntoIterator<Item = &'a Directive>) -> Self {
        let mut db = Self::new();
        for directive in directives {
            if let Directive::Price(price) = directive {
                db.add_price(price);
            }
        }
        db.sort_prices();
        db
    }

    /// Sort all price entries by date and rebuild the conversion
    /// index.
    ///
    /// Call this after adding prices to ensure lookups work correctly.
    pub fn sort_prices(&mut self) {
        for entries in self.prices.values_mut() {
            entries.sort_by_key(|e| e.date);
        }
        self.rebuild_lookup();
    }

    /// Rebuild the conversion index from the raw entries.
    ///
    /// Record the observation and its inverse together. An explicit zero
    /// makes the inverse unavailable until the next observation. Future
    /// quotes cannot influence a tie or erase a historical write-down.
    fn rebuild_lookup(&mut self) {
        self.lookup.clear();
        for raw in &self.raw_seq {
            let inverse = Number::ONE.checked_div(&raw.rate);
            for (base, quote, rate) in [
                (&raw.base, &raw.quote, Some(raw.rate.clone())),
                (&raw.quote, &raw.base, inverse),
            ] {
                self.lookup
                    .entry(base.clone())
                    .or_default()
                    .entry(quote.clone())
                    .or_default()
                    .push((raw.date, rate));
            }
        }
        for list in self.lookup.values_mut().flat_map(|map| map.values_mut()) {
            list.sort_by_key(|entry| entry.0);
        }
    }

    /// Add a price directive to the database.
    pub fn add_price(&mut self, price: &PriceDirective) {
        let entry = PriceEntry {
            date: price.date,
            price: price.amount.number.clone(),
            currency: price.amount.currency.clone(),
        };

        self.raw_seq.push(RawPrice {
            base: price.currency.clone(),
            quote: price.amount.currency.clone(),
            date: price.date,
            rate: price.amount.number.clone(),
        });
        self.prices
            .entry(price.currency.clone())
            .or_default()
            .push(entry);
    }

    /// Get the price of a currency on or before a given date.
    ///
    /// Returns the most recent rate for the pair from the conversion
    /// index — which holds both directions of every pair, so a rate
    /// declared as `quote → base` is found (inverted) exactly like a
    /// direct one, with date recency deciding between them (#1759).
    /// Falls back to a chained lookup (A→B→C) when the pair has no
    /// rates at all.
    pub fn get_price(&self, base: &str, quote: &str, date: NaiveDate) -> Option<Number> {
        // Same currency = price of 1
        if base == quote {
            return Some(Number::ONE);
        }

        if let Some((_, rate)) = self.observation_at(base, quote, date) {
            return rate;
        }
        self.get_chained_price(base, quote, date)
    }

    fn observation_at(
        &self,
        base: &str,
        quote: &str,
        date: NaiveDate,
    ) -> Option<(NaiveDate, Option<Number>)> {
        let list = self.lookup.get(base)?.get(quote)?;
        let idx = list.partition_point(|entry| entry.0 <= date);
        idx.checked_sub(1).map(|i| list[i].clone())
    }

    /// Same lookup as [`Self::get_price`], returning the date too. The
    /// chained path ranking needs it: how good a chain is depends on when its
    /// legs were quoted, not only on what they were quoted at.
    fn lookup_dated_at(
        &self,
        base: &str,
        quote: &str,
        date: NaiveDate,
    ) -> Option<(NaiveDate, Number)> {
        let (day, rate) = self.observation_at(base, quote, date)?;
        Some((day, rate?))
    }

    /// Latest (date, rate) for the pair.
    fn lookup_dated_latest(&self, base: &str, quote: &str) -> Option<(NaiveDate, Number)> {
        let (day, rate) = self.lookup.get(base)?.get(quote)?.last().cloned()?;
        Some((day, rate?))
    }

    /// Try to find a price through an intermediate currency.
    /// For A→C, try to find A→B and B→C for some intermediate B.
    ///
    /// This is a rustledger extension — beancount's price map has no
    /// transitive lookups, and answers an unreachable pair by leaving the
    /// amount unconverted. One hop only; both legs read the bidirectional
    /// index, so no per-leg inverse handling is needed.
    ///
    /// Path selection and the stale-chain policy are described on
    /// [`Self::best_chain`], which both chained lookups share.
    fn get_chained_price(&self, base: &str, quote: &str, date: NaiveDate) -> Option<Number> {
        self.best_chain(base, quote, |b, q| self.lookup_dated_at(b, q, date))
            .map(|(_, rate)| rate)
    }

    /// Shared body of both chained lookups.
    ///
    /// Both legs are dated the same way the caller asks for, so a leg that is
    /// merely NEWER than the other is fine: valuing a 07-10 stock close with
    /// an 07-11 exchange rate is ordinary, and refusing it would be stricter
    /// than any comparable tool.
    ///
    /// Paths are ranked by the evidence behind them rather than by spelling.
    /// A chain is only as current as its OLDEST leg -- multiplying a 2010
    /// `A -> B` by a 2024 `B -> C` yields a figure that looks 2024-dated but
    /// rests on 2010 data -- so the path whose oldest leg is most recent wins,
    /// then the one whose legs sit closest together, then the currency name so
    /// the order stays total and stable.
    ///
    /// This replaced a purely alphabetical tie-break. That rule reached only
    /// two pairs in the whole corpus, but it reached them for no reason: the
    /// real case is BTC to CNY routed via USD or USDT, where the answers
    /// differ by 68% purely because one route's quotes stop 16 months
    /// earlier, and `USD` happened to sort ahead of `USDT`.
    ///
    /// This does not make a stale chain unavailable, and deliberately so: a
    /// stale DIRECT price is returned without complaint too, so refusing only
    /// the chained case would be an inconsistent rule rather than a stricter
    /// one. Staleness as such is #2152.
    fn best_chain<'a, F>(
        &'a self,
        base: &str,
        quote: &str,
        first_leg: F,
    ) -> Option<(&'a str, Number)>
    where
        F: Fn(&str, &str) -> Option<(NaiveDate, Number)>,
    {
        let inner = self.lookup.get(base)?;
        let mut intermediates: Vec<&rustledger_core::Currency> = inner.keys().collect();
        intermediates.sort_unstable_by_key(|c| c.as_str());

        let mut best: Option<(std::cmp::Reverse<NaiveDate>, i64, &str, Number)> = None;
        for intermediate in intermediates {
            if intermediate.as_str() == quote {
                continue; // Already tried direct
            }
            let Some((leg1_date, rate1)) = first_leg(base, intermediate.as_str()) else {
                continue;
            };
            let Some((leg2_date, rate2)) = first_leg(intermediate.as_str(), quote) else {
                continue;
            };
            // The chain is only as current as its oldest leg.
            let effective = leg1_date.min(leg2_date);
            let gap = i64::from((leg1_date - leg2_date).get_days().abs());
            let candidate = (
                std::cmp::Reverse(effective),
                gap,
                intermediate.as_str(),
                rate1 * rate2,
            );
            let better = best.as_ref().is_none_or(|current| {
                (candidate.0, candidate.1, candidate.2) < (current.0, current.1, current.2)
            });
            if better {
                best = Some(candidate);
            }
        }
        best.map(|(_, _, via, rate)| (via, rate))
    }

    /// Portfolio valuation ranks paths by their oldest observation.
    /// Ties prefer one quote. BQL retains its direct-first semantics.
    pub(crate) fn rate_path<'a>(
        &'a self,
        base: &'a str,
        quote: &'a str,
        date: NaiveDate,
        is_cash: impl Fn(&str) -> bool,
    ) -> Option<Vec<(&'a str, NaiveDate, Number)>> {
        if base == quote {
            return Some(Vec::new());
        }
        let direct = self.observation_at(base, quote, date);
        // A security can be written down to zero. Currency rates must be
        // positive, even as one leg of a cross rate.
        // Keep the date of an invalid quote as a cutoff. A newer valid
        // cross can replace it, but an older path must not revive it.
        if direct.as_ref().is_none_or(|(day, _)| *day < date)
            && let Some((via, _)) = self.best_chain(base, quote, |b, q| {
                if (b == base && !is_cash(q)) || (b != base && !is_cash(b)) {
                    return None;
                }
                self.lookup_dated_at(b, q, date)
                    .filter(|(_, r)| r > &Number::ZERO || !is_cash(b))
            })
            && let Some((first, a)) = self.lookup_dated_at(base, via, date)
            && let Some((second, b)) = self.lookup_dated_at(via, quote, date)
            && direct
                .as_ref()
                .is_none_or(|(day, _)| first.min(second) > *day)
        {
            return Some(vec![(via, first, a), (quote, second, b)]);
        }
        let (day, rate) = direct?;
        let rate = rate?;
        if is_cash(base) && rate <= Number::ZERO {
            return None;
        }
        Some(vec![(quote, day, rate)])
    }

    /// Get the latest price of a currency (most recent date).
    ///
    /// Same direction-blind semantics as [`Self::get_price`], using
    /// each pair's most recent rate.
    pub fn get_latest_price(&self, base: &str, quote: &str) -> Option<Number> {
        // Same currency = price of 1
        if base == quote {
            return Some(Number::ONE);
        }

        if let Some((_, rate)) = self
            .lookup
            .get(base)
            .and_then(|quotes| quotes.get(quote))
            .and_then(|series| series.last())
        {
            return rate.clone();
        }

        // Try chained lookup (A→B→C where B is an intermediate currency)
        self.get_chained_latest_price(base, quote)
    }

    /// Latest-rate variant of [`Self::get_chained_price`].
    fn get_chained_latest_price(&self, base: &str, quote: &str) -> Option<Number> {
        self.best_chain(base, quote, |b, q| self.lookup_dated_latest(b, q))
            .map(|(_, rate)| rate)
    }

    /// Convert an amount to a target currency.
    ///
    /// Returns `None` if no conversion rate is available.
    pub fn convert(&self, amount: &Amount, to_currency: &str, date: NaiveDate) -> Option<Amount> {
        if amount.currency == to_currency {
            return Some(amount.clone());
        }

        self.get_price(&amount.currency, to_currency, date)
            .map(|price| Amount::new(&amount.number * price, to_currency))
    }

    /// Adapt this price index to the returns engine's
    /// [`PriceOracle`](rustledger_returns::PriceOracle) trait.
    ///
    /// The single `PriceDatabase` → `PriceOracle` bridge in the codebase, so
    /// `rustledger-returns` stays a leaf (it reaches prices only through the
    /// trait) and no consumer re-derives the adapter. Used by
    /// [`crate::returns::scope_returns`] / [`crate::returns::scopes_returns`] and
    /// the CLI/component returns paths.
    #[must_use]
    pub const fn as_oracle(&self) -> PriceDbOracle<'_> {
        PriceDbOracle(self)
    }

    /// Convert an amount using the latest available price.
    ///
    /// Returns `None` if no conversion rate is available.
    pub fn convert_latest(&self, amount: &Amount, to_currency: &str) -> Option<Amount> {
        if amount.currency == to_currency {
            return Some(amount.clone());
        }

        self.get_latest_price(&amount.currency, to_currency)
            .map(|price| Amount::new(&amount.number * price, to_currency))
    }

    /// Get all currencies that have prices defined.
    pub fn currencies(&self) -> impl Iterator<Item = &str> {
        self.prices.keys().map(rustledger_core::Currency::as_str)
    }

    /// Check if a currency has any prices defined.
    pub fn has_prices(&self, currency: &str) -> bool {
        self.prices.contains_key(currency)
    }

    /// Get the number of price entries.
    pub fn len(&self) -> usize {
        self.prices.values().map(Vec::len).sum()
    }

    /// Check if the database is empty.
    pub fn is_empty(&self) -> bool {
        self.prices.is_empty()
    }

    /// Iterate over every price entry as `(base, date, price, quote)`,
    /// grouped by base currency in no particular order. Each entry is
    /// one `Price` directive (user-written or plugin-inserted); the
    /// `#prices` BQL table is built from these.
    pub fn iter_entries(&self) -> impl Iterator<Item = (&str, NaiveDate, Number, &str)> {
        self.prices.iter().flat_map(|(base, entries)| {
            entries
                .iter()
                .map(move |e| (base.as_str(), e.date, e.price.clone(), e.currency.as_str()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustledger_core::dec;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        rustledger_core::naive_date(y, m, d).unwrap()
    }

    #[test]
    fn test_price_lookup() {
        let mut db = PriceDatabase::new();

        // Add some prices
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "AAPL".into(),
            amount: Amount::new(dec!(150.00), "USD"),
            meta: Default::default(),
        });

        db.add_price(&PriceDirective {
            date: date(2024, 6, 1),
            currency: "AAPL".into(),
            amount: Amount::new(dec!(180.00), "USD"),
            meta: Default::default(),
        });

        // Sort after adding
        db.sort_prices();

        // Lookup on exact date
        assert_eq!(
            db.get_price("AAPL", "USD", date(2024, 1, 1)),
            Some(dec!(150.00))
        );

        // Lookup on later date gets most recent
        assert_eq!(
            db.get_price("AAPL", "USD", date(2024, 6, 15)),
            Some(dec!(180.00))
        );

        // Lookup between dates gets earlier price
        assert_eq!(
            db.get_price("AAPL", "USD", date(2024, 3, 15)),
            Some(dec!(150.00))
        );

        // Lookup before any price returns None
        assert_eq!(db.get_price("AAPL", "USD", date(2023, 12, 31)), None);
    }

    #[test]
    fn test_inverse_price() {
        let mut db = PriceDatabase::new();

        // Add USD in terms of EUR
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "USD".into(),
            amount: Amount::new(dec!(0.92), "EUR"),
            meta: Default::default(),
        });

        // Sort
        db.sort_prices();

        // Can lookup USD->EUR
        assert_eq!(
            db.get_price("USD", "EUR", date(2024, 1, 1)),
            Some(dec!(0.92))
        );

        // Can lookup EUR->USD via inverse
        let inverse = db.get_price("EUR", "USD", date(2024, 1, 1)).unwrap();
        // 1/0.92 ≈ 1.087
        assert!(inverse > dec!(1.08) && inverse < dec!(1.09));
    }

    #[test]
    fn test_convert() {
        let mut db = PriceDatabase::new();

        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "AAPL".into(),
            amount: Amount::new(dec!(150.00), "USD"),
            meta: Default::default(),
        });

        db.sort_prices();

        let shares = Amount::new(dec!(10), "AAPL");
        let usd = db.convert(&shares, "USD", date(2024, 1, 1)).unwrap();

        assert_eq!(usd.number, dec!(1500.00));
        assert_eq!(usd.currency, "USD");
    }

    #[test]
    fn test_same_currency_convert() {
        let db = PriceDatabase::new();
        let amount = Amount::new(dec!(100), "USD");

        let result = db.convert(&amount, "USD", date(2024, 1, 1)).unwrap();
        assert_eq!(result.number, dec!(100));
        assert_eq!(result.currency, "USD");
    }

    #[test]
    fn test_from_directives() {
        let directives = vec![
            Directive::Price(PriceDirective {
                date: date(2024, 1, 1),
                currency: "AAPL".into(),
                amount: Amount::new(dec!(150.00), "USD"),
                meta: Default::default(),
            }),
            Directive::Price(PriceDirective {
                date: date(2024, 1, 1),
                currency: "EUR".into(),
                amount: Amount::new(dec!(1.10), "USD"),
                meta: Default::default(),
            }),
        ];

        let db = PriceDatabase::from_directives(&directives);

        assert_eq!(db.len(), 2);
        assert!(db.has_prices("AAPL"));
        assert!(db.has_prices("EUR"));
    }

    #[test]
    fn test_chained_price_lookup() {
        let mut db = PriceDatabase::new();

        // Add AAPL -> USD price
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "AAPL".into(),
            amount: Amount::new(dec!(150.00), "USD"),
            meta: Default::default(),
        });

        // Add USD -> EUR price
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "USD".into(),
            amount: Amount::new(dec!(0.92), "EUR"),
            meta: Default::default(),
        });

        // Sort
        db.sort_prices();

        // Direct lookup AAPL -> USD works
        assert_eq!(
            db.get_price("AAPL", "USD", date(2024, 1, 1)),
            Some(dec!(150.00))
        );

        // Direct lookup USD -> EUR works
        assert_eq!(
            db.get_price("USD", "EUR", date(2024, 1, 1)),
            Some(dec!(0.92))
        );

        // Chained lookup AAPL -> EUR should work (AAPL -> USD -> EUR)
        // 150 USD * 0.92 EUR/USD = 138 EUR
        let chained = db.get_price("AAPL", "EUR", date(2024, 1, 1)).unwrap();
        assert_eq!(chained, dec!(138.00));
    }

    #[test]
    fn test_chained_price_with_inverse() {
        let mut db = PriceDatabase::new();

        // Add BTC -> USD price
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "BTC".into(),
            amount: Amount::new(dec!(40000.00), "USD"),
            meta: Default::default(),
        });

        // Add EUR -> USD price (inverse of what we need for USD -> EUR)
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "EUR".into(),
            amount: Amount::new(dec!(1.10), "USD"),
            meta: Default::default(),
        });

        // Sort
        db.sort_prices();

        // BTC -> EUR should work via BTC -> USD -> EUR
        // BTC -> USD = 40000
        // USD -> EUR = 1/1.10 ≈ 0.909
        // BTC -> EUR = 40000 / 1.10 ≈ 36363.63
        let chained = db.get_price("BTC", "EUR", date(2024, 1, 1)).unwrap();
        // 40000 / 1.10 = 36363.636363...
        assert!(chained > dec!(36363) && chained < dec!(36364));
    }

    /// When several one-hop paths exist, the best-supported one wins, and it
    /// is the same one every run.
    ///
    /// The three tests around this one each build a single chain, so nothing
    /// pinned the multi-path behavior: the ranking could have been dropped in
    /// a refactor and they would all still pass (#2152).
    ///
    /// Two properties, in order of what matters. First, a chain is only as
    /// current as its OLDEST leg, so the path resting on more recent data
    /// wins even when the other sorts first alphabetically -- this is the case
    /// that used to go the wrong way. Second, when the evidence is equally
    /// good the currency name breaks the tie, which is what keeps the answer
    /// repeatable rather than dependent on hash-map order.
    #[test]
    fn chained_price_prefers_the_better_supported_path() {
        // AAAA sorts first but its data stops in 2019; ZZZZ sorts last and is
        // current. Modeled on ledger_prices.beancount, where the real BTC to
        // CNY pair has exactly this shape and the two answers differ by 68%.
        let stale_vs_fresh = || {
            let mut db = PriceDatabase::new();
            db.add_price(&price(date(2019, 7, 16), "XCOIN", dec!(10757.30), "AAAA"));
            db.add_price(&price(date(2019, 7, 16), "AAAA", dec!(6.95), "CNY"));
            db.add_price(&price(date(2020, 11, 24), "XCOIN", dec!(19107.45), "ZZZZ"));
            db.add_price(&price(date(2020, 11, 24), "ZZZZ", dec!(6.5868), "CNY"));
            db.sort_prices();
            db
        };
        let db = stale_vs_fresh();
        assert_eq!(
            db.get_latest_price("XCOIN", "CNY"),
            Some(dec!(19107.45) * dec!(6.5868)),
            "the path with the more recent oldest-leg must win, not the one that sorts first",
        );
        assert_eq!(
            db.get_price("XCOIN", "CNY", date(2021, 1, 1)),
            Some(dec!(19107.45) * dec!(6.5868)),
            "the as-of variant must rank paths the same way the latest variant does",
        );

        // Equally-supported paths: same dates on both, so the name decides and
        // keeps the answer stable. Rebuilt repeatedly because the underlying
        // map is a hash map, and insertion-order luck shows up across
        // constructions rather than within one run.
        let equally_good = || {
            let mut db = PriceDatabase::new();
            db.add_price(&price(date(2024, 1, 5), "XCOIN", dec!(2.00), "AAA"));
            db.add_price(&price(date(2024, 1, 5), "AAA", dec!(10.00), "USD"));
            db.add_price(&price(date(2024, 1, 5), "XCOIN", dec!(5.00), "MMM"));
            db.add_price(&price(date(2024, 1, 5), "MMM", dec!(10.00), "USD"));
            db.sort_prices();
            db
        };
        for _ in 0..8 {
            let db = equally_good();
            assert_eq!(
                db.get_price("XCOIN", "USD", date(2024, 6, 1)),
                Some(dec!(20.00))
            );
            assert_eq!(db.get_latest_price("XCOIN", "USD"), Some(dec!(20.00)));
        }
    }

    #[test]
    fn test_chained_price_no_path() {
        let mut db = PriceDatabase::new();

        // Add AAPL -> USD price
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "AAPL".into(),
            amount: Amount::new(dec!(150.00), "USD"),
            meta: Default::default(),
        });

        // Add GBP -> EUR price (disconnected from USD)
        db.add_price(&PriceDirective {
            date: date(2024, 1, 1),
            currency: "GBP".into(),
            amount: Amount::new(dec!(1.17), "EUR"),
            meta: Default::default(),
        });

        // Sort
        db.sort_prices();

        // No path from AAPL to GBP
        assert_eq!(db.get_price("AAPL", "GBP", date(2024, 1, 1)), None);
    }

    // ============================================================================
    // Transaction postings never feed the database (issue #3393)
    // ============================================================================
    //
    // Beancount's `build_price_map` reads `Price` entries only. A
    // posting's `@` / `@@` price or cost reaches it only once the
    // `implicit_prices` plugin has inserted a `Price` directive for it,
    // so `from_directives` ignores transactions entirely.

    /// The posting shapes the `implicit_prices` plugin turns into a
    /// price — `@`, `@@`, cost only, cost plus `@` — add nothing to the
    /// database without that plugin.
    #[test]
    fn test_from_directives_ignores_transaction_prices() {
        use rustledger_core::{CostSpec, Posting, PriceAnnotation, Transaction};

        let per_unit_cost = |value| {
            CostSpec::default()
                .with_number(rustledger_core::CostNumber::PerUnit { value })
                .with_currency("EUR")
        };
        let directives = vec![
            // `@` per-unit annotation.
            Directive::Transaction(
                Transaction::new(date(2024, 1, 15), "At")
                    .with_synthesized_posting(
                        Posting::new("Assets:Euro", Amount::new(dec!(100), "EUR"))
                            .with_price(PriceAnnotation::unit(Amount::new(dec!(1.10), "USD"))),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(dec!(-110.00), "USD"),
                    )),
            ),
            // `@@` total annotation.
            Directive::Transaction(
                Transaction::new(date(2024, 1, 15), "AtAt")
                    .with_synthesized_posting(
                        Posting::new("Assets:Stocks", Amount::new(dec!(-10), "ABC"))
                            .with_price(PriceAnnotation::total(Amount::new(dec!(1500), "USD"))),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(dec!(1500), "USD"),
                    )),
            ),
            // Cost only.
            Directive::Transaction(
                Transaction::new(date(2024, 1, 10), "Cost")
                    .with_synthesized_posting(
                        Posting::new("Assets:Stocks", Amount::new(dec!(10), "XYZ"))
                            .with_cost(per_unit_cost(dec!(50.00))),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(dec!(-500.00), "EUR"),
                    )),
            ),
            // Cost plus `@`.
            Directive::Transaction(
                Transaction::new(date(2024, 1, 15), "Cost and price")
                    .with_synthesized_posting(
                        Posting::new("Assets:Stocks", Amount::new(dec!(-5), "DEF"))
                            .with_cost(per_unit_cost(dec!(1.25)))
                            .with_price(PriceAnnotation::unit(Amount::new(dec!(1.40), "EUR"))),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(dec!(7.00), "EUR"),
                    )),
            ),
        ];

        let db = PriceDatabase::from_directives(&directives);

        assert!(db.is_empty());
        assert_eq!(db.len(), 0);
        assert_eq!(db.get_price("EUR", "USD", date(2024, 1, 15)), None);
        assert_eq!(db.get_price("ABC", "USD", date(2024, 1, 15)), None);
        assert_eq!(db.get_price("XYZ", "EUR", date(2024, 1, 10)), None);
        assert_eq!(db.get_price("DEF", "EUR", date(2024, 1, 15)), None);
        assert_eq!(
            db.convert_latest(&Amount::new(dec!(100), "EUR"), "USD"),
            None
        );
    }

    /// A transaction's `@` price does not override or add to a `price`
    /// directive: the latest rate is the directive's, even though the
    /// transaction is later and priced differently.
    #[test]
    fn test_from_directives_transaction_price_does_not_shadow_directive() {
        use rustledger_core::{Posting, PriceAnnotation, Transaction};

        let directives = vec![
            Directive::Price(PriceDirective {
                date: date(2024, 1, 10),
                currency: "ABC".into(),
                amount: Amount::new(dec!(1.30), "EUR"),
                meta: Default::default(),
            }),
            Directive::Transaction(
                Transaction::new(date(2024, 1, 15), "Sell")
                    .with_synthesized_posting(
                        Posting::new("Assets:Stocks", Amount::new(dec!(-5), "ABC"))
                            .with_price(PriceAnnotation::unit(Amount::new(dec!(1.40), "EUR"))),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(dec!(7.00), "EUR"),
                    )),
            ),
        ];

        let db = PriceDatabase::from_directives(&directives);

        assert_eq!(db.len(), 1);
        assert_eq!(db.get_latest_price("ABC", "EUR"), Some(dec!(1.30)));
        assert_eq!(
            db.get_price("ABC", "EUR", date(2024, 1, 15)),
            Some(dec!(1.30))
        );
    }

    /// With the `implicit_prices` plugin, its output — one Price
    /// directive per priced posting, appended next to the transactions
    /// it came from — is exactly what the database holds: two
    /// transactions on the same date at the same price give two
    /// entries (as bean-query's `#prices` shows, #1006), and the
    /// transactions themselves add none.
    #[test]
    fn test_from_directives_counts_plugin_prices_once() {
        use rustledger_core::{CostSpec, Posting, Transaction};

        let sale = |narration, units, cash| {
            Directive::Transaction(
                Transaction::new(date(2017, 12, 15), narration)
                    .with_synthesized_posting(
                        Posting::new("Assets:Stock", Amount::new(units, "BAM")).with_cost(
                            CostSpec::default()
                                .with_number(rustledger_core::CostNumber::PerUnit {
                                    value: dec!(0.5113),
                                })
                                .with_currency("EUR"),
                        ),
                    )
                    .with_synthesized_posting(Posting::new(
                        "Assets:Cash",
                        Amount::new(cash, "EUR"),
                    )),
            )
        };
        let plugin_price = || {
            Directive::Price(PriceDirective {
                date: date(2017, 12, 15),
                currency: "BAM".into(),
                amount: Amount::new(dec!(0.5113), "EUR"),
                meta: Default::default(),
            })
        };
        let directives = vec![
            plugin_price(),
            plugin_price(),
            sale("Sale 1", dec!(-10), dec!(5.113)),
            sale("Sale 2", dec!(-20), dec!(10.226)),
        ];

        let db = PriceDatabase::from_directives(&directives);

        assert_eq!(db.len(), 2);
        assert_eq!(
            db.get_price("BAM", "EUR", date(2017, 12, 15)),
            Some(dec!(0.5113))
        );
    }

    // ============================================================================
    // Issue #1759 regressions — direction-blind date recency
    // ============================================================================
    //
    // Beancount's `build_price_map` materializes both directions of
    // every pair, so a lookup picks the most recent rate regardless
    // of which direction it was declared in. Pre-fix, rustledger
    // returned any direct entry before consulting the inverse
    // direction, so an OLDER direct rate shadowed a NEWER inverse
    // one.

    fn price(date_: NaiveDate, base: &str, number: Number, quote: &str) -> PriceDirective {
        PriceDirective {
            date: date_,
            currency: base.into(),
            amount: Amount::new(number, quote),
            meta: Default::default(),
        }
    }

    /// The core #1759 shape: USD→GBP declared on the 12th, GBP→USD
    /// declared on the 13th. The newer inverse must win for USD→GBP.
    #[test]
    fn test_newer_inverse_beats_older_direct() {
        let mut db = PriceDatabase::new();
        db.add_price(&price(date(2026, 7, 12), "USD", dec!(0.7472), "GBP"));
        db.add_price(&price(date(2026, 7, 13), "GBP", dec!(1.2655), "USD"));
        db.sort_prices();

        // Latest USD→GBP is the 13th's inverted GBP→USD rate.
        assert_eq!(
            db.get_latest_price("USD", "GBP"),
            Some(Number::ONE / dec!(1.2655))
        );
        assert_eq!(
            db.get_price("USD", "GBP", date(2026, 7, 13)),
            Some(Number::ONE / dec!(1.2655))
        );
        // On the 12th the direct rate is still the most recent.
        assert_eq!(
            db.get_price("USD", "GBP", date(2026, 7, 12)),
            Some(dec!(0.7472))
        );
        // And the other direction mirrors it.
        assert_eq!(db.get_latest_price("GBP", "USD"), Some(dec!(1.2655)));
        assert_eq!(
            db.get_price("GBP", "USD", date(2026, 7, 12)),
            Some(Number::ONE / dec!(0.7472))
        );
    }

    /// Symmetric sanity: when the DIRECT rate is newer it still wins.
    #[test]
    fn test_newer_direct_beats_older_inverse() {
        let mut db = PriceDatabase::new();
        db.add_price(&price(date(2026, 7, 12), "GBP", dec!(1.2655), "USD"));
        db.add_price(&price(date(2026, 7, 13), "USD", dec!(0.7472), "GBP"));
        db.sort_prices();

        assert_eq!(db.get_latest_price("USD", "GBP"), Some(dec!(0.7472)));
    }

    #[test]
    fn future_prices_do_not_erase_a_zero_or_revive_its_inverse() {
        let mut db = PriceDatabase::new();
        let cutoff = date(2023, 1, 2);
        db.add_price(&price(date(2023, 1, 1), "ABC", dec!(10), "EUR"));
        db.add_price(&price(cutoff, "ABC", Number::ZERO, "EUR"));
        db.sort_prices();
        assert_eq!(db.get_latest_price("EUR", "ABC"), None);
        for day in 1..=3 {
            db.add_price(&price(date(2024, 1, day), "EUR", dec!(0.1), "ABC"));
            db.sort_prices();
            assert_eq!(db.get_price("ABC", "EUR", cutoff), Some(Number::ZERO));
            assert_eq!(db.get_price("EUR", "ABC", cutoff), None);
        }
    }

    #[test]
    fn price_products_distinguish_zero_from_underflow_and_overflow() {
        let day = date(2023, 1, 1);
        for (a, b, expected) in [
            (
                Number::new(1, 18),
                Number::new(1, 11),
                Some(Number::new(1, 29)),
            ),
            (Number::MAX, dec!(2), Some(Number::MAX * 2)),
            (dec!(1), Number::ZERO, Some(Number::ZERO)),
            (
                Number::new(1, 18),
                Number::new(1, 10),
                Some(Number::new(1, 28)),
            ),
        ] {
            let mut db = PriceDatabase::new();
            db.add_price(&price(day, "TOK", a.clone(), "USD"));
            db.add_price(&price(day, "USD", b, "EUR"));
            db.sort_prices();
            let amount = Amount::new(a, "USD");
            assert_eq!(db.get_price("TOK", "EUR", day), expected);
            assert_eq!(db.get_latest_price("TOK", "EUR"), expected);
            assert_eq!(db.convert(&amount, "EUR", day).map(|v| v.number), expected);
            assert_eq!(
                db.convert_latest(&amount, "EUR").map(|v| v.number),
                expected
            );
        }
    }

    #[test]
    fn latest_quote_wins_even_in_the_less_frequent_direction() {
        let mut db = PriceDatabase::new();
        db.add_price(&price(date(2026, 7, 10), "USD", dec!(0.75), "GBP"));
        db.add_price(&price(date(2026, 7, 12), "USD", dec!(0.7472), "GBP"));
        db.add_price(&price(date(2026, 7, 13), "GBP", dec!(1.2655), "USD"));
        db.sort_prices();

        // Merged USD→GBP list: 10th direct, 12th direct, 13th inverted.
        assert_eq!(
            db.get_price("USD", "GBP", date(2026, 7, 11)),
            Some(dec!(0.75))
        );
        assert_eq!(
            db.get_price("USD", "GBP", date(2026, 7, 12)),
            Some(dec!(0.7472))
        );
        assert_eq!(
            db.get_latest_price("USD", "GBP"),
            Some(Number::ONE / dec!(1.2655))
        );
    }

    /// The last quote of the day wins in both directions.
    #[test]
    fn test_same_date_direct_and_inverse_last_wins() {
        let mut db = PriceDatabase::new();
        db.add_price(&price(date(2026, 7, 12), "USD", dec!(0.75), "GBP"));
        db.add_price(&price(date(2026, 7, 12), "GBP", dec!(1.25), "USD"));
        db.sort_prices();

        // 1/1.25 = 0.8 — the inverted entry replaces the direct one.
        assert_eq!(
            db.get_price("USD", "GBP", date(2026, 7, 12)),
            Some(dec!(0.8))
        );
        assert_eq!(db.get_latest_price("GBP", "USD"), Some(dec!(1.25)));
    }

    /// Zero rates (zero-cost postings, e.g. gifted options) stay in
    /// their declared direction but are never inverted — no division
    /// by zero, and the reverse direction simply has no rate.
    #[test]
    fn test_zero_rate_not_inverted() {
        let mut db = PriceDatabase::new();
        db.add_price(&price(date(2026, 7, 12), "OPT", Number::ZERO, "USD"));
        db.sort_prices();

        assert_eq!(
            db.get_price("OPT", "USD", date(2026, 7, 12)),
            Some(Number::ZERO)
        );
        assert_eq!(db.get_price("USD", "OPT", date(2026, 7, 12)), None);
    }

    /// End-to-end #1759 shape via `from_directives`: the Price
    /// directives the `implicit_prices` plugin emits for the issue's
    /// Format C (`12.70 USD @@ 9.49 GBP`, USD→GBP on the 12th) and
    /// Format D (`-18.68 GBP @ 1.2655 USD`, GBP→USD on the 13th). The
    /// newer one, declared as the inverse, wins.
    #[test]
    fn test_plugin_inverse_price_wins_by_date() {
        let directives = vec![
            Directive::Price(price(
                date(2026, 7, 12),
                "USD",
                dec!(9.49) / dec!(12.70),
                "GBP",
            )),
            Directive::Price(price(date(2026, 7, 13), "GBP", dec!(1.2655), "USD")),
        ];
        let db = PriceDatabase::from_directives(&directives);

        // Beancount converts 100 USD to 79.02 GBP using the 13th's
        // inverted rate, not 74.72 GBP from the 12th's direct one.
        let converted = db
            .convert_latest(&Amount::new(dec!(100.00), "USD"), "GBP")
            .expect("USD→GBP rate available");
        assert_eq!(converted.number.round_dp(2), dec!(79.02));

        // The raw provenance store is untouched by the index build:
        // both entries remain, in their declared directions.
        assert_eq!(db.len(), 2);
    }

    /// Chained lookups go through the bidirectional index too: an
    /// inverse-declared leg participates in an A→B→C path with the
    /// same date-recency rule per leg.
    #[test]
    fn test_chained_lookup_uses_newest_rate_per_leg() {
        let mut db = PriceDatabase::new();
        // AAPL→USD.
        db.add_price(&price(date(2026, 7, 10), "AAPL", dec!(150.00), "USD"));
        // USD→EUR twice: old direct, newer inverse.
        db.add_price(&price(date(2026, 7, 11), "USD", dec!(0.92), "EUR"));
        db.add_price(&price(date(2026, 7, 12), "EUR", dec!(1.10), "USD"));
        db.sort_prices();

        // AAPL→EUR = 150 × (1/1.10), not 150 × 0.92.
        assert_eq!(
            db.get_latest_price("AAPL", "EUR"),
            Some(dec!(150.00) * (Number::ONE / dec!(1.10)))
        );
    }
}
