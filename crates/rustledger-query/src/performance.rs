//! Daily portfolio performance over validated, booked and pad-expanded history.
//!
//! Monetary values and period growth factors stay exact. Only annual rates
//! and the derived money-weighted estimate cross the numerical boundary.

mod analysis;
mod classification;
use crate::PriceDatabase;
pub use classification::tagged_groups;
use classification::{Role, Selection};
use jiff::tz::TimeZone;
use rustledger_core::{Directive, NaiveDate as Date, Number, Transaction, is_subaccount_or_equal};
use rustledger_returns::{AccountRole, CashFlow, Scope, annualized_rate, money_weighted};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How to treat the explicitly selected expense accounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Treatment {
    /// Include recorded fees and taxes.
    #[default]
    Net,
    /// Add back taxes.
    PreTax,
    /// Add back fees and taxes.
    Gross,
}

/// Concrete, inclusive dates. Resolve relative periods once in the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Include group diagnostics when replaying the total row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub grouped: bool,
    /// Named returns group within the supplied parent portfolio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// First included reporting day.
    pub start: Date,
    /// Last included reporting day.
    pub end: Date,
    /// IANA zone for timed events. Date-only facts keep their day.
    #[serde(default = "utc")]
    pub timezone: String,
    /// Common unit of account.
    #[serde(default)]
    pub currency: String,
    /// Account prefixes, including settlement cash by default.
    pub investments: Vec<String>,
    /// Associated gain and other income accounts.
    #[serde(default)]
    pub income: Vec<String>,
    /// Linked dividend accounts.
    #[serde(default)]
    pub dividends: Vec<String>,
    /// Posted realized gains and losses.
    #[serde(default)]
    pub gains: Vec<String>,
    /// Linked interest accounts.
    #[serde(default)]
    pub interest: Vec<String>,
    /// Linked fee accounts.
    #[serde(default)]
    pub fees: Vec<String>,
    /// Linked tax accounts.
    #[serde(default)]
    pub taxes: Vec<String>,
    /// Limit investment legs to these commodities. An empty list includes all.
    #[serde(default)]
    pub securities: Vec<String>,
    /// Cash denominations for separating direct FX from security movements.
    #[serde(default)]
    pub cash: Vec<String>,
    /// Cost treatment.
    #[serde(default)]
    pub treatment: Treatment,
    /// Optional maximum age for each leg of a conversion.
    #[serde(default)]
    pub max_age_days: Option<u32>,
}

fn utc() -> String {
    "UTC".into()
}

/// A rate as used, including the actual date of the underlying quote.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Quote {
    /// Day valued.
    pub as_of: Date,
    /// Observation day.
    pub observed: Date,
    /// Source commodity.
    pub base: String,
    /// Destination commodity.
    pub quote: String,
    /// Index of the original price in the booked snapshot.
    pub source_index: usize,
    /// Original timestamp (including offset and precision), or date only.
    pub source_moment: String,
    /// Optional source supplied on the price directive.
    pub source: Option<String>,
    /// True if the published pair was read in the opposite direction.
    pub inverse: bool,
    /// Units of quote per base.
    pub rate: Number,
}

/// How the original journal supports an allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PaymentEvidence {
    /// The booked transfer identifies both endpoints.
    Explicit,
    /// The payment is determined by the amounts and account.
    Unique,
    /// The share was calculated from a pooled amount.
    Proportional,
    /// The aggregate is known but the split is not.
    Unresolved,
}

/// One payment in the booked transaction. Both amounts are exact.
#[derive(Clone, Debug, Serialize)]
pub struct Payment {
    /// Original posting supplying the payment.
    pub source_posting: usize,
    /// Original posting receiving it.
    pub destination_posting: usize,
    /// Fee, tax, transfer or exchange.
    pub purpose: &'static str,
    /// Whether this link is recorded, determined or proportional.
    pub evidence: PaymentEvidence,
    /// Amount in the source currency.
    pub paid: rustledger_core::Amount,
    /// Amount in the destination currency.
    pub received: rustledger_core::Amount,
    /// Destination units per source unit.
    pub rate: Number,
}

/// One auditable boundary crossing or attributed posting.
#[derive(Debug, Serialize)]
pub struct Entry {
    /// Reporting date.
    pub date: Date,
    /// Zero-based index in the booked snapshot.
    pub index: usize,
    /// Stable identifier when present.
    pub event_id: Option<String>,
    /// Source account.
    pub account: String,
    /// Source commodity.
    pub commodity: String,
    /// Signed posting units.
    pub units: Number,
    /// Original posting within the booked transaction, also for split rows.
    pub posting_index: usize,
    /// Other posting indices that determine the amount or its funding.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub related_postings: Vec<usize>,
    /// Individual payment evidence for this part of the posting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub payments: Vec<Payment>,
    /// Unresolved when a charge can only be reported in aggregate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_evidence: Option<PaymentEvidence>,
    /// Zero-based source sale posting for a computed gain, including outside sales.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_from: Option<usize>,
    /// Classification within this selection.
    pub kind: &'static str,
    /// Signed value for cash-flow and P&L legs. Holdings contribute units.
    pub value: Option<Number>,
    /// Trade consideration when available. Transfers use market quotes.
    pub consideration: Option<rustledger_core::Amount>,
}

/// One link in the time-weighted calculation.
#[derive(Debug, Serialize)]
pub struct Link {
    /// Last day of the link.
    pub date: Date,
    /// Starting market value.
    pub opening: Number,
    /// Beginning-of-day inflows.
    pub deposits: Number,
    /// End-of-day outflows, including any expense add-backs.
    pub withdrawals: Number,
    /// End-of-day market value.
    pub closing: Number,
    /// Growth factor. Empty stretches have no factor.
    pub factor: Option<Number>,
}

/// Return values are ratios, with 1 representing 100%.
#[derive(Debug, Serialize)]
pub struct Performance {
    /// Resolved scope and settings.
    pub request: Request,
    /// Effective group boundaries. Replay the parent request to preserve context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_selection: Option<Request>,
    /// Version of the calculation convention.
    pub method: &'static str,
    /// BLAKE3 of the canonical booked input, before applying a report zone.
    pub snapshot: String,
    /// Fingerprint of the ledger revision, resolved request, calculation and evidence.
    pub report_id: String,
    /// Inclusive UTC start and exclusive UTC end for timed events.
    pub utc_bounds: [String; 2],
    /// Quantities at the preceding close.
    pub opening_units: BTreeMap<String, Number>,
    /// Quantities at the final close.
    pub closing_units: BTreeMap<String, Number>,
    /// Market value before the first day.
    pub opening: Number,
    /// End market value.
    pub closing: Number,
    /// Contributions including in-kind movements.
    pub deposits: Number,
    /// Capital withdrawn or distributed.
    pub withdrawals: Number,
    /// Profit after all recorded costs.
    pub net_profit: Number,
    /// Amount added to net profit by the treatment.
    pub add_back: Number,
    /// Profit under the requested treatment.
    pub profit: Number,
    /// Dividend income.
    pub dividends: Number,
    /// Interest income.
    pub interest: Number,
    /// Realized gains, including the computed component below.
    pub realized_gains: Number,
    /// Realized gains inferred from offsetting disposals without a booked amount.
    pub derived_gains: Number,
    /// Other linked income by account, including booked realized gains.
    pub income: BTreeMap<String, Number>,
    /// Recorded fees.
    pub fees: Number,
    /// Recorded taxes.
    pub taxes: Number,
    /// Currency effects when the native quote path stays consistent.
    pub fx: Option<Number>,
    /// Per-asset change in native market value less trades at consideration.
    pub local_gains: BTreeMap<String, Number>,
    /// Corresponding native denominations.
    pub denominations: BTreeMap<String, String>,
    /// Residual after linked income, expenses and identified FX.
    pub market_change: Number,
    /// Exact time-weighted period return.
    pub twr: Option<Number>,
    /// Estimate, actual days over 365.
    pub annualized_twr: Option<f64>,
    /// Money-weighted annual estimate.
    pub xirr: Option<f64>,
    /// Equivalent money-weighted rate over the measurement span.
    pub period_mwr: Option<f64>,
    /// Actual postings used to measure cash flows and costs.
    pub entries: Vec<Entry>,
    /// Time-weighted growth calculation.
    pub links: Vec<Link>,
    /// All conversion legs, including inverse rates.
    pub quotes: BTreeSet<Quote>,
    /// Missing rates, old observations and undefined results.
    pub warnings: BTreeSet<String>,
}

// The last quote of either direction wins on a local day, in the same
// order as PriceDatabase. Keep references into the immutable snapshot.
type QuoteSources<'a> = BTreeMap<(Date, &'a str, &'a str), (usize, &'a rustledger_core::Price)>;

fn pair<'a>(day: Date, a: &'a str, b: &'a str) -> (Date, &'a str, &'a str) {
    (day, a.min(b), a.max(b))
}

struct Prices<'a> {
    sources: &'a QuoteSources<'a>,
    db: &'a PriceDatabase,
    request: &'a Request,
    quotes: BTreeSet<Quote>,
    warnings: BTreeSet<String>,
}

impl Prices<'_> {
    fn convert(&mut self, units: &Number, base: &str, date: Date) -> Result<Number, String> {
        if units.is_zero() {
            return Ok(Number::ZERO);
        }
        let target = &self.request.currency;
        let path = self
            .db
            .rate_path(base, target, date, |c| self.request.is_cash(c))
            .ok_or_else(|| format!("no price for {base} in {target} on {date}"))?;
        let mut result = units.clone();
        let mut from = base;
        for (to, observed, rate) in path {
            let age = (date - observed).get_days().unsigned_abs();
            if self.request.max_age_days.is_some_and(|max| age > max) {
                return Err(format!(
                    "{from}/{to} price from {observed} is {age} days old on {date}"
                ));
            }
            if age >= 30 {
                self.warnings.insert(format!(
                    "{from}/{to} price from {observed} is {age} days old on {date}"
                ));
            }
            result *= &rate;
            let &(source_index, price) = self
                .sources
                .get(&pair(observed, from, to))
                .ok_or_else(|| format!("missing quote evidence for {from}/{to} on {observed}"))?;
            let metadata = |key: &str| match price.meta.get(key) {
                Some(rustledger_core::MetaValue::String(value)) => Some(value.clone()),
                _ => None,
            };
            self.quotes.insert(Quote {
                source_index,
                source_moment: metadata("executed_at").unwrap_or_else(|| price.date.to_string()),
                source: metadata("source"),
                inverse: price.currency.as_str() != from,
                as_of: date,
                observed,
                base: from.to_string(),
                quote: to.to_string(),
                rate,
            });
            from = to;
        }
        Ok(result)
    }

    fn value(&mut self, holdings: &Holdings, date: Date) -> Result<Number, String> {
        holdings.iter().try_fold(Number::ZERO, |total, (base, n)| {
            Ok(total + self.convert(n, base, date)?)
        })
    }
}

type Holdings = BTreeMap<String, Number>;

#[derive(Default)]
struct Totals {
    deposits: Number,
    withdrawals: Number,
    add_back: Number,
    fees: Number,
    taxes: Number,
    dividends: Number,
    interest: Number,
    realized_gains: Number,
    derived_gains: Number,
    income: Holdings,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Growth {
    last: Number,
    factor: Option<Number>,
    error: Option<String>,
    links: Vec<Link>,
}

impl Growth {
    fn link(&mut self, date: Date, deposits: Number, withdrawals: Number, closing: Number) {
        let start = &self.last + &deposits;
        let end = &closing + &withdrawals;
        let factor = if self.last < Number::ZERO
            || closing < Number::ZERO
            || end < Number::ZERO
            || start <= Number::ZERO
        {
            if !self.last.is_zero() || !end.is_zero() || !closing.is_zero() {
                self.error = Some(format!("TWR undefined for nonpositive capital on {date}"));
            }
            None
        } else {
            let factor = end / start;
            *self.factor.get_or_insert(Number::ONE) *= &factor;
            Some(factor)
        };
        self.links.push(Link {
            date,
            opening: self.last.clone(),
            deposits,
            withdrawals,
            closing: closing.clone(),
            factor,
        });
        self.last = closing;
    }
}

fn previous(date: Date) -> Result<Date, String> {
    date.yesterday().map_err(|e| e.to_string())
}

// Average exposure within the report only. Tax lots stay with booking.
// Release the corresponding native and reporting bases at each disposal.
#[derive(Default)]
struct Exposure {
    units: Number,
    native: Number,
    reporting: Number,
}

#[derive(Default)]
struct Attribution {
    local: Holdings,
    denomination: BTreeMap<String, String>,
    positions: BTreeMap<String, Exposure>,
    fx: Number,
    error: Option<String>,
}

impl Attribution {
    fn record(
        &mut self,
        prices: &mut Prices<'_>,
        asset: &str,
        delta: &Number,
        date: Date,
        trade: Option<&rustledger_core::Amount>,
    ) {
        if self.error.is_some() || delta.is_zero() {
            return;
        }
        if let Err(e) = self.movement(prices, asset, delta, date, trade) {
            self.error = Some(e);
        }
    }

    fn movement(
        &mut self,
        prices: &mut Prices<'_>,
        asset: &str,
        delta: &Number,
        date: Date,
        trade: Option<&rustledger_core::Amount>,
    ) -> Result<(), String> {
        let req = prices.request;
        let (native, amount, rate) = if asset == req.currency || req.is_cash(asset) {
            (
                asset,
                delta.clone(),
                prices.convert(&Number::ONE, asset, date)?,
            )
        } else if let Some(weight) = trade {
            let unit = weight.currency.as_str();
            (
                unit,
                weight.number.clone(),
                prices.convert(&Number::ONE, unit, date)?,
            )
        } else {
            let path = prices
                .db
                .rate_path(asset, &req.currency, date, |c| req.is_cash(c))
                .ok_or_else(|| format!("no native price for {asset} on {date}"))?;
            let (to, _, price) = &path[0];
            prices.convert(delta, asset, date)?;
            (
                *to,
                delta * price,
                path.get(1).map_or(Number::ONE, |(_, _, r)| r.clone()),
            )
        };
        let existing = self
            .denomination
            .entry(asset.to_string())
            .or_insert_with(|| native.to_string());
        if existing != native {
            return Err(format!(
                "inconsistent quote currencies for {asset} ({existing}, {native})"
            ));
        }
        *self.local.entry(asset.into()).or_default() -= &amount;
        let held = self.positions.entry(asset.into()).or_default();
        let mut added = amount;
        if !held.units.is_zero() && held.units.is_sign_negative() != delta.is_sign_negative() {
            let closed = held.units.abs().min(delta.abs());
            let fraction = &closed / held.units.abs();
            let native_basis = &held.native * &fraction;
            let basis = &held.reporting * &fraction;
            self.fx += &native_basis * &rate - &basis;
            held.native -= native_basis;
            held.reporting -= basis;
            added *= Number::ONE - closed / delta.abs();
        }
        held.native += &added;
        held.reporting += added * rate;
        held.units += delta;
        Ok(())
    }

    fn finish(
        self,
        prices: &mut Prices<'_>,
    ) -> (Holdings, BTreeMap<String, String>, Option<Number>) {
        if let Some(e) = self.error {
            prices
                .warnings
                .insert(format!("FX and native attribution unavailable: {e}"));
            return (Holdings::new(), BTreeMap::new(), None);
        }
        (self.local, self.denomination, Some(self.fx))
    }
}

struct Day {
    changes: Holdings,
    deposits: Number,
    withdrawals: Number,
}

impl Day {
    fn collect(
        prices: &mut Prices<'_>,
        selection: &Selection<'_>,
        portfolio: Option<&Scope>,
        totals: &mut Totals,
        attribution: &mut Attribution,
        date: Date,
        transactions: &[(usize, &Transaction)],
    ) -> Result<Self, String> {
        let req = prices.request;
        let mut day = Self {
            changes: Holdings::new(),
            deposits: Number::ZERO,
            withdrawals: Number::ZERO,
        };
        for &(index, tx) in transactions {
            let mut boundary = Number::ZERO;
            for leg in selection.classify(tx)? {
                let p = leg.posting;
                let a = &leg.units;
                let kind = match leg.role {
                    Role::Holding => "holding",
                    Role::Internal => "internal",
                    Role::External => "external",
                    Role::Linked(name) => name,
                    Role::Outside => continue,
                };
                let payment_evidence = leg
                    .payments
                    .iter()
                    .map(|p| p.evidence)
                    .max_by_key(|e| *e == PaymentEvidence::Proportional)
                    .or_else(|| {
                        matches!(kind, "fee" | "tax").then_some(PaymentEvidence::Unresolved)
                    });
                if payment_evidence == Some(PaymentEvidence::Unresolved) {
                    prices.warnings.insert(format!(
                        "Unresolved {kind} payment for {} on {date}, transaction {index}",
                        p.account
                    ));
                }
                let internal = leg.role == Role::Internal;
                if internal || leg.role == Role::Holding {
                    *day.changes.entry(a.currency.to_string()).or_default() += &a.number;
                    if leg.unpriced_sale() {
                        attribution.error = Some(format!(
                            "ambiguous sale proceeds for {} on {date}",
                            a.currency
                        ));
                    }
                    let paid = leg.settlement;
                    if !internal {
                        attribution.record(
                            prices,
                            a.currency.as_str(),
                            &a.number,
                            date,
                            paid.as_ref(),
                        );
                    }
                    totals.entries.push(Entry {
                        date,
                        index,
                        event_id: tx.execution().and_then(|k| k.event_id()).map(String::from),
                        posting_index: leg.index,
                        related_postings: leg.related,
                        payments: leg.payments,
                        payment_evidence,
                        derived_from: leg.derived_from,
                        account: p.account.to_string(),
                        commodity: a.currency.to_string(),
                        units: a.number.clone(),
                        kind,
                        value: None,
                        consideration: paid,
                    });
                    continue;
                }
                if a.number.is_zero() {
                    continue;
                }
                let role = kind;
                let execution = leg.settlement;
                let valued = execution.as_ref().unwrap_or(a);
                let value = prices.convert(&valued.number, valued.currency.as_str(), date)?;
                let mut adjust = false;
                match role {
                    "external" => {
                        boundary += &value;
                        if portfolio.is_some_and(|parent| {
                            req.role(parent, tx, &p.account, a.currency.as_str()) != Role::External
                        }) {
                            prices.warnings.insert(format!("group is not self-contained: the flow through {} is internal to the full portfolio",p.account));
                        }
                    }
                    "fee" => {
                        totals.fees += &value;
                        adjust = req.treatment == Treatment::Gross;
                    }
                    "tax" => {
                        totals.taxes += &value;
                        adjust = req.treatment != Treatment::Net;
                    }
                    "dividend" => totals.dividends -= &value,
                    "gain" => totals.realized_gains -= &value,
                    "derived-gain" => {
                        totals.realized_gains -= &value;
                        totals.derived_gains -= &value;
                    }
                    "interest" => totals.interest -= &value,
                    _ => *totals.income.entry(p.account.to_string()).or_default() -= &value,
                }
                if adjust {
                    totals.add_back += &value;
                    day.withdrawals += &value;
                }
                totals.entries.push(Entry {
                    date,
                    index,
                    posting_index: leg.index,
                    related_postings: leg.related,
                    payments: leg.payments,
                    payment_evidence,
                    derived_from: leg.derived_from,
                    event_id: tx.execution().and_then(|k| k.event_id()).map(String::from),
                    account: p.account.to_string(),
                    commodity: a.currency.to_string(),
                    units: a.number.clone(),
                    kind: role,
                    value: Some(value),
                    consideration: execution,
                });
            }
            // Net change returned to the payer inside a compound transaction.
            // Independent transactions on the same day still retain both sides.
            if boundary < Number::ZERO {
                day.deposits -= &boundary;
                totals.deposits -= boundary;
            } else {
                day.withdrawals += &boundary;
                totals.withdrawals += boundary;
            }
        }
        Ok(day)
    }

    fn apply(&self, holdings: &mut Holdings) {
        for (c, n) in &self.changes {
            let balance = holdings.entry(c.clone()).or_default();
            *balance += n;
            if balance.is_zero() {
                holdings.remove(c);
            }
        }
    }
}

/// Preserve the engine's diagnostic without host-specific source paths.
#[must_use]
pub fn validation_warning(code: Option<&str>, message: &str) -> String {
    match code {
        Some(code) => format!("{code}: {message}"),
        None => message.to_owned(),
    }
}

/// Shared daily index for one validated, booked and pad-expanded snapshot.
pub struct History<'a> {
    validation_warnings: &'a BTreeSet<String>,
    groups: Vec<&'a Directive>,
    account_groups: BTreeMap<String, String>,
    db: PriceDatabase,
    sources: QuoteSources<'a>,
    price_days: BTreeSet<Date>,
    accounts: BTreeMap<String, BTreeSet<String>>,
    days: BTreeMap<Date, Vec<(usize, &'a Transaction)>>,
    zone: TimeZone,
    snapshot: String,
}

impl<'a> History<'a> {
    /// Project timestamps once for all periods and groups in the same zone.
    ///
    /// # Errors
    /// Unknown timezone, invalid clock data or an unserializable snapshot.
    pub fn new(
        directives: &'a [Directive],
        timezone: &str,
        validation_warnings: &'a BTreeSet<String>,
    ) -> Result<Self, String> {
        let zone = TimeZone::get(timezone).map_err(|e| e.to_string())?;
        let mut digest = blake3::Hasher::new();
        serde_json::to_writer(&mut digest, directives).map_err(|e| e.to_string())?;
        let snapshot = digest.finalize().to_hex().to_string();
        let mut db = PriceDatabase::new();
        let mut quotes = Vec::new();
        let mut price_days = BTreeSet::new();
        let mut accounts = BTreeMap::<String, BTreeSet<String>>::new();
        let mut groups = Vec::new();
        let mut account_groups = BTreeMap::new();
        let mut history = BTreeMap::<Date, Vec<(usize, &Transaction)>>::new();
        for (index, d) in directives.iter().enumerate() {
            let moment = d.moment()?;
            let day = moment.date_in(&zone);
            match d {
                Directive::Open(open) => {
                    if open.meta.contains_key("returns-group") {
                        groups.push(d);
                        if let Some(rustledger_core::MetaValue::String(name)) =
                            open.meta.get("returns-group")
                        {
                            account_groups.insert(open.account.to_string(), name.clone());
                        }
                    }
                    accounts
                        .entry(open.account.to_string())
                        .or_default()
                        .extend(open.currencies.iter().map(ToString::to_string));
                }
                Directive::Transaction(tx) => {
                    for p in &tx.postings {
                        if let Some(a) = p.amount() {
                            accounts
                                .entry(p.account.to_string())
                                .or_default()
                                .insert(a.currency.to_string());
                        }
                    }
                    history.entry(day).or_default().push((index, tx));
                }
                Directive::Price(p) => {
                    let instant = match moment {
                        rustledger_core::Moment::Date(_) => None,
                        rustledger_core::Moment::Instant(ts) => Some(ts),
                    };
                    quotes.push((day, instant, index, p));
                    price_days.insert(day);
                    history.entry(day).or_default();
                }
                _ => {}
            }
        }
        // Rank within each reporting day, preserving the engine's tie order.
        // A date-only observation precedes every timed quote for that day.
        quotes.sort_by_key(|&(day, instant, ..)| (day, instant));
        let mut sources = QuoteSources::new();
        for (day, _, index, p) in quotes {
            sources.insert(
                pair(day, p.currency.as_str(), p.amount.currency.as_str()),
                (index, p),
            );
            let mut price = p.clone();
            price.date = day;
            db.add_price(&price);
        }
        db.sort_prices();
        Ok(Self {
            validation_warnings,
            groups,
            account_groups,
            db,
            sources,
            price_days,
            accounts,
            days: history,
            zone,
            snapshot,
        })
    }

    fn validated_scope(&self, req: &Request) -> Result<Scope, String> {
        let scope = req.scope()?;
        let mut symbols = BTreeSet::new();
        for prefix in &req.investments {
            let mut found = false;
            for (account, units) in &self.accounts {
                if is_subaccount_or_equal(account, prefix)
                    && scope.classify(account) == AccountRole::Investment
                {
                    found = true;
                    symbols.extend(units.iter().map(String::as_str));
                }
            }
            if !found {
                return Err(format!("no investment account matches {prefix}"));
            }
        }
        for (role, prefixes) in req.categories() {
            for prefix in prefixes {
                if !self.accounts.keys().any(|account| {
                    is_subaccount_or_equal(account, prefix)
                        && scope.classify(account) == AccountRole::Income
                        && req.category(account) == role
                }) {
                    return Err(format!("no {role} account matches {prefix}"));
                }
            }
        }
        for symbol in &req.securities {
            if !symbols.contains(symbol.as_str()) {
                return Err(format!("unknown security {symbol} in selected accounts"));
            }
        }
        if TimeZone::get(&req.timezone).map_err(|e| e.to_string())? != self.zone {
            return Err("report and history timezones differ".into());
        }
        Ok(scope)
    }

    fn selection(
        &self,
        req: &Request,
        parent: &Scope,
        warnings: &mut BTreeSet<String>,
    ) -> Result<Option<Request>, String> {
        if !req.grouped && req.group.is_none() {
            return Ok(None);
        }
        let groups = tagged_groups(
            self.groups.iter().copied(),
            parent,
            req.end,
            &mut |message| {
                warnings.insert(message);
            },
        );
        if groups.is_empty() {
            warnings.insert("no returns-group metadata in scope".into());
        }
        let Some(name) = &req.group else {
            return Ok(None);
        };
        groups
            .into_iter()
            .find(|(tag, _)| tag == name)
            .map(|(_, scope)| Some(req.select_group(scope)))
            .ok_or_else(|| format!("unknown portfolio group {name:?}"))
    }

    /// First nonzero holding selected by the same rules as the daily report.
    /// # Errors
    /// Invalid scope or no holding before the requested end.
    pub fn inception(&self, req: &Request) -> Result<Date, String> {
        let parent = self.validated_scope(req)?;
        let rules = req.rules(&parent, &self.account_groups);
        let selected = self.selection(req, &parent, &mut BTreeSet::new())?;
        let req = selected.as_ref().unwrap_or(req);
        let group = selected
            .as_ref()
            .map(|r| self.validated_scope(r))
            .transpose()?;
        let scope = group.as_ref().unwrap_or(&parent);
        let selection = Selection {
            grouped: selected.is_some(),
            request: req,
            scope,
            rules,
        };
        for (&date, transactions) in self.days.range(..=req.end) {
            for &(_, tx) in transactions {
                if selection
                    .classify(tx)?
                    .iter()
                    .any(|leg| leg.role == Role::Holding && !leg.units.number.is_zero())
                {
                    return Ok(date);
                }
            }
        }
        Err("no selected holdings before the end date".into())
    }

    /// Measure one portfolio over the requested reporting days.
    ///
    /// # Errors
    /// Invalid parameters, unresolved units or missing required valuations.
    pub fn calculate(&self, request: &Request) -> Result<Performance, String> {
        let parent_scope = self.validated_scope(request)?;
        let mut warnings = self.validation_warnings.clone();
        let selected = self.selection(request, &parent_scope, &mut warnings)?;
        let req = selected.as_ref().unwrap_or(request);
        let group = selected
            .as_ref()
            .map(|r| self.validated_scope(r))
            .transpose()?;
        let scope = group.as_ref().unwrap_or(&parent_scope);
        let parent = selected.as_ref().map(|_| &parent_scope);
        let selection = Selection {
            grouped: selected.is_some(),
            request: req,
            scope,
            rules: request.rules(&parent_scope, &self.account_groups),
        };
        let midnight = |d: Date| {
            self.zone
                .to_timestamp(d.at(0, 0, 0, 0))
                .map(|z| z.to_string())
                .map_err(|e| e.to_string())
        };
        let utc_bounds = [
            midnight(req.start)?,
            midnight(req.end.tomorrow().map_err(|e| e.to_string())?)?,
        ];
        let mut prices = Prices {
            db: &self.db,
            sources: &self.sources,
            request: req,
            quotes: BTreeSet::new(),
            warnings,
        };
        let mut holdings = Holdings::new();
        let mut totals = Totals::default();
        let mut attribution = Attribution::default();
        // Opening inventory needs booked quantities only. Earlier execution
        // prices and gain allocations have no bearing on the previous close.
        for transactions in self.days.range(..req.start).map(|(_, txs)| txs) {
            for &(_, tx) in transactions {
                for posting in &tx.postings {
                    let units = posting.amount().ok_or_else(|| {
                        format!("unresolved amount on {} in {}", tx.date, posting.account)
                    })?;
                    if req.role(scope, tx, &posting.account, units.currency.as_str())
                        == Role::Holding
                    {
                        *holdings.entry(units.currency.to_string()).or_default() += &units.number;
                    }
                }
            }
        }
        holdings.retain(|_, amount| !amount.is_zero());
        let before = previous(req.start)?;
        let opening_units = holdings.clone();
        let opening = prices.value(&holdings, before)?;
        for (asset, n) in &holdings {
            attribution.record(&mut prices, asset, n, before, None);
        }
        let mut growth = Growth {
            last: opening.clone(),
            ..Growth::default()
        };
        let mut flows = vec![CashFlow::new(before, -&opening)];
        let mut last_mark = before;
        for (&date, transactions) in self.days.range(req.start..=req.end) {
            let day = Day::collect(
                &mut prices,
                &selection,
                parent,
                &mut totals,
                &mut attribution,
                date,
                transactions,
            )?;
            let boundary = !day.deposits.is_zero() || !day.withdrawals.is_zero();
            if boundary {
                flows.push(CashFlow::new(date, &day.withdrawals - &day.deposits));
                // Recheck the age of the previous close before a deposit.
                let prior = previous(date)?;
                if growth.error.is_none() && !day.deposits.is_zero() && prior > last_mark {
                    match prices.value(&holdings, prior) {
                        Ok(mark) => growth.link(prior, Number::ZERO, Number::ZERO, mark),
                        Err(e) => growth.error = Some(e),
                    }
                }
            }
            day.apply(&mut holdings);
            // Only a change to this portfolio can require another close.
            // Comparing the selected paths also catches a newly invalid inverse.
            if growth.error.is_none()
                && (boundary
                    || (date < req.end
                        && (day.changes.values().any(|n| !n.is_zero())
                            || (self.price_days.contains(&date)
                                && holdings.keys().any(|base| {
                                    self.db
                                        .rate_path(base, &req.currency, date, |c| req.is_cash(c))
                                        != self.db.rate_path(base, &req.currency, last_mark, |c| {
                                            req.is_cash(c)
                                        })
                                })))))
            {
                match prices.value(&holdings, date) {
                    Ok(mark) => growth.link(date, day.deposits, day.withdrawals, mark),
                    Err(e) => growth.error = Some(e),
                }
                last_mark = date;
            }
        }
        let closing = prices.value(&holdings, req.end)?;
        for (asset, n) in &holdings {
            attribution.record(&mut prices, asset, &(-n), req.end, None);
        }
        let (local_gains, denominations, fx) = attribution.finish(&mut prices);
        flows.push(CashFlow::new(req.end, closing.clone()));
        let (xirr, period_mwr) = money_weighted(&flows, &mut prices.warnings);
        if growth.error.is_none() && last_mark != req.end {
            growth.link(req.end, Number::ZERO, Number::ZERO, closing.clone());
        }
        let mut annualized_twr = None;
        let twr = if let Some(e) = growth.error {
            prices.warnings.insert(format!("TWR unavailable: {e}"));
            None
        } else if let Some(factor) = growth.factor {
            annualized_twr = if factor.is_zero() {
                Some(-1.0)
            } else {
                annualized_rate(&factor, (req.end - before).get_days()).filter(|rate| *rate > -1.0)
            };
            if annualized_twr.is_none() {
                prices
                    .warnings
                    .insert("Annualized TWR outside numerical range".into());
            }
            Some(factor - Number::ONE)
        } else {
            prices
                .warnings
                .insert("TWR unavailable: no invested capital".into());
            None
        };
        let net_profit = &closing - &opening - &totals.deposits + &totals.withdrawals;
        let profit = &net_profit + &totals.add_back;
        let market_change = &net_profit + &totals.fees + &totals.taxes
            - &totals.dividends
            - &totals.interest
            - &totals.realized_gains
            - totals.income.values().sum::<Number>()
            - fx.clone().unwrap_or_default();
        let mut result = Performance {
            request: request.clone(),
            group_selection: selected.clone(),
            method: "daily-v10/start-inflows/end-outflows/actual-365",
            snapshot: self.snapshot.clone(),
            report_id: String::new(),
            utc_bounds,
            opening_units,
            closing_units: holdings,
            opening,
            closing,
            deposits: totals.deposits,
            withdrawals: totals.withdrawals,
            net_profit,
            add_back: totals.add_back,
            profit,
            dividends: totals.dividends,
            interest: totals.interest,
            realized_gains: totals.realized_gains,
            derived_gains: totals.derived_gains,
            income: totals.income,
            fees: totals.fees,
            taxes: totals.taxes,
            fx,
            local_gains,
            denominations,
            market_change,
            twr,
            annualized_twr,
            xirr,
            period_mwr,
            entries: totals.entries,
            links: growth.links,
            quotes: prices.quotes,
            warnings: prices.warnings,
        };
        // Keep platform-specific floating-point estimates out of the identity.
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(
            &mut hash,
            &(
                &result.snapshot,
                &result.request,
                &result.group_selection,
                &result.warnings,
                result.method,
                &result.utc_bounds,
                &result.entries,
                &result.quotes,
                &result.links,
            ),
        )
        .map_err(|e| e.to_string())?;
        result.report_id = hash.finalize().to_hex().to_string();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validation_evidence_changes_report_identity_only() {
        let request: Request = serde_json::from_str(r#"{"start":"2024-01-01","end":"2024-01-02","currency":"EUR","investments":["Assets:Broker"]}"#).unwrap();
        let data = [Directive::Open(rustledger_core::Open::new(
            request.start,
            "Assets:Broker",
        ))];
        let calculate = |warnings: &BTreeSet<String>| {
            History::new(&data, "UTC", warnings)
                .unwrap()
                .calculate(&request)
                .unwrap()
        };
        let clean = calculate(&BTreeSet::new());
        let warned = calculate(&BTreeSet::from(["E3005: test".to_string()]));
        assert_eq!(clean.snapshot, warned.snapshot);
        assert_eq!(clean.profit, warned.profit);
        assert_ne!(clean.report_id, warned.report_id);
        assert!(warned.warnings.contains("E3005: test"));
    }
}
