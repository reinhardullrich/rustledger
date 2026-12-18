//! Portfolio selection and transaction classification shared by all daily reports.
use super::{
    Holdings, Payment, Request,
    analysis::{Analysis, Rules},
};
use rustledger_core::{Amount, Number, Posting, Transaction, is_subaccount_or_equal};
use rustledger_returns::{AccountRole, Scope};
use std::collections::{BTreeMap, BTreeSet};

/// Collect tagged groups in the parent portfolio through the reporting date.
/// Callers rendering diagnostics must escape ledger text.
pub fn tagged_groups<'a>(
    directives: impl IntoIterator<Item = &'a rustledger_core::Directive>,
    whole_scope: &Scope,
    end_date: rustledger_core::NaiveDate,
    warn: &mut dyn FnMut(String),
) -> Vec<(String, Scope)> {
    use rustledger_core::{Directive, MetaValue};
    // group name -> (investment accounts, income accounts)
    let mut groups: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    // (account, group) for every tagged in-scope account, for the overlap check.
    let mut tagged: Vec<(String, String)> = Vec::new();

    for directive in directives {
        let Directive::Open(open) = directive else {
            continue;
        };
        // Bound grouping by the report horizon, exactly as flow extraction and
        // valuation are: an account opened after `--end` does not exist yet in
        // the reported period, so it must not form a (spurious, all-zero) group.
        if open.date > end_date {
            continue;
        }
        let account = open.account.to_string();
        let name = match open.meta.get("returns-group") {
            Some(MetaValue::String(name)) => name.clone(),
            Some(_) => {
                warn(format!(
                    "returns-group on {account} ignored: value must be a quoted string"
                ));
                continue;
            }
            None => continue,
        };
        let role = whole_scope.classify(&account);
        if role == AccountRole::External {
            warn(format!(
                "returns-group on {account} ignored: not under --investments or --income"
            ));
            continue;
        }
        let bucket = groups.entry(name.clone()).or_default();
        if role == AccountRole::Income {
            bucket.1.push(account.clone());
        } else {
            bucket.0.push(account.clone());
        }
        tagged.push((account, name));
    }

    if groups.contains_key("TOTAL") {
        warn(
            "group named \"TOTAL\" collides with the whole-portfolio total row in text/CSV output"
                .into(),
        );
    }
    // Cross-group prefix overlap: `Scope` classifies by prefix, so a tagged
    // account that is an ancestor of (or identical to) another group's tagged
    // account silently values the same holding in both groups.
    for (i, (a, group_a)) in tagged.iter().enumerate() {
        for (b, group_b) in &tagged[i + 1..] {
            if group_a != group_b && (is_subaccount_or_equal(a, b) || is_subaccount_or_equal(b, a))
            {
                warn(format!(
                    "accounts {a} (group {group_a}) and {b} (group {group_b}) overlap by prefix; \
                     the shared holding is counted in both groups"
                ));
            }
        }
    }

    groups
        .into_iter()
        .map(|(name, (investment, income))| (name, Scope::new(investment, income)))
        .collect()
}

// ISO 4217 currency codes from iso-codes 4.20.1. Exclude accounting
// units, funds, metals and test codes. Other bridges require explicit opt-in.
pub(super) fn cash_symbol(symbol: &str, cash: &[String]) -> bool {
    const FIAT: &[&str] = &[
        "AED", "AFN", "ALL", "AMD", "AOA", "ARS", "AUD", "AWG", "AZN", "BAM", "BBD", "BDT", "BHD",
        "BIF", "BMD", "BND", "BOB", "BRL", "BSD", "BTN", "BWP", "BYN", "BZD", "CAD", "CDF", "CHF",
        "CLP", "CNY", "COP", "CRC", "CUP", "CVE", "CZK", "DJF", "DKK", "DOP", "DZD", "EGP", "ERN",
        "ETB", "EUR", "FJD", "FKP", "GBP", "GEL", "GHS", "GIP", "GMD", "GNF", "GTQ", "GYD", "HKD",
        "HNL", "HTG", "HUF", "IDR", "ILS", "INR", "IQD", "IRR", "ISK", "JMD", "JOD", "JPY", "KES",
        "KGS", "KHR", "KMF", "KPW", "KRW", "KWD", "KYD", "KZT", "LAK", "LBP", "LKR", "LRD", "LSL",
        "LYD", "MAD", "MDL", "MGA", "MKD", "MMK", "MNT", "MOP", "MRU", "MUR", "MVR", "MWK", "MXN",
        "MYR", "MZN", "NAD", "NGN", "NIO", "NOK", "NPR", "NZD", "OMR", "PAB", "PEN", "PGK", "PHP",
        "PKR", "PLN", "PYG", "QAR", "RON", "RSD", "RUB", "RWF", "SAR", "SBD", "SCR", "SDG", "SEK",
        "SGD", "SHP", "SLE", "SOS", "SRD", "SSP", "STN", "SVC", "SYP", "SZL", "THB", "TJS", "TMT",
        "TND", "TOP", "TRY", "TTD", "TWD", "TZS", "UAH", "UGX", "USD", "UYU", "UZS", "VED", "VES",
        "VND", "VUV", "WST", "XAF", "XCD", "XCG", "XOF", "XPF", "YER", "ZAR", "ZMW", "ZWG",
    ];
    FIAT.binary_search(&symbol).is_ok() || cash.iter().any(|c| c == symbol)
}

pub(super) fn category_for(
    categories: [(&'static str, &[String]); 6],
    account: &str,
) -> Option<&'static str> {
    categories
        .into_iter()
        .flat_map(|(name, prefixes)| prefixes.iter().map(move |p| (p, name)))
        .filter(|(p, _)| is_subaccount_or_equal(account, p))
        .max_by_key(|(p, _)| p.len())
        .map(|(_, name)| name)
}

impl Request {
    pub(super) fn is_cash(&self, symbol: &str) -> bool {
        cash_symbol(symbol, &self.cash)
    }
    pub(super) fn category(&self, account: &str) -> &'static str {
        category_for(self.categories(), account).unwrap_or("income")
    }
    /// Resolve a missing reporting unit once, before selecting investments.
    /// # Errors
    /// No currency was supplied by either the caller or the journal.
    pub fn resolve_currency(&mut self, operating: &[String]) -> Result<(), String> {
        if self.currency.is_empty() {
            self.currency = operating
                .first()
                .ok_or("specify --currency or operating_currency")?
                .clone();
        }
        Ok(())
    }

    pub(super) fn categories(&self) -> [(&'static str, &[String]); 6] {
        [
            ("income", &self.income),
            ("dividend", &self.dividends),
            ("gain", &self.gains),
            ("interest", &self.interest),
            ("fee", &self.fees),
            ("tax", &self.taxes),
        ]
    }

    /// Narrow this report to a named account group, retaining cost categories.
    #[must_use]
    pub(super) fn select_group(&self, scope: Scope) -> Self {
        let (investments, accounts) = scope.into_prefixes();
        let roots: Vec<_> = investments.iter().chain(&accounts).collect();
        // Keep every exception below a tagged root, including investment
        // accounts nested inside fee or income accounts.
        let intersect = |prefixes: &[String], mut selected: Vec<String>| {
            for prefix in prefixes {
                if roots
                    .iter()
                    .any(|root| is_subaccount_or_equal(prefix, root))
                    && !selected.contains(prefix)
                {
                    selected.push(prefix.clone());
                }
            }
            selected
        };
        let linked = |role: &str, prefixes: &[String]| {
            intersect(
                prefixes,
                accounts
                    .iter()
                    .filter(|a| self.category(a) == role)
                    .cloned()
                    .collect(),
            )
        };
        Self {
            investments: intersect(&self.investments, investments.clone()),
            income: linked("income", &self.income),
            dividends: linked("dividend", &self.dividends),
            gains: linked("gain", &self.gains),
            interest: linked("interest", &self.interest),
            fees: linked("fee", &self.fees),
            taxes: linked("tax", &self.taxes),
            grouped: false,
            group: None,
            ..self.clone()
        }
    }

    /// Resolve and validate the portfolio boundary.
    /// # Errors
    /// Invalid dates, currency or account selection.
    pub fn scope(&self) -> Result<Scope, String> {
        if self.end < self.start {
            return Err("end precedes start".into());
        }
        if !rustledger_parser::is_valid_currency(&self.currency) || self.investments.is_empty() {
            return Err("a valid currency and investment accounts are required".into());
        }
        let mut seen = BTreeSet::new();
        for p in self
            .investments
            .iter()
            .chain(self.categories().into_iter().flat_map(|(_, a)| a))
        {
            if !rustledger_parser::is_valid_account_name(&format!("{p}:Holding")) || !seen.insert(p)
            {
                return Err(format!("invalid or repeated account prefix {p:?}"));
            }
        }
        if self
            .securities
            .iter()
            .chain(&self.cash)
            .any(|s| !rustledger_parser::is_valid_currency(s))
        {
            return Err("invalid commodity".into());
        }
        Ok(Scope::new(
            self.investments.clone(),
            self.categories()
                .into_iter()
                .flat_map(|(_, a)| a.iter().cloned())
                .collect(),
        ))
    }

    pub(super) fn role(
        &self,
        scope: &Scope,
        tx: &Transaction,
        account: &rustledger_core::Account,
        commodity: &str,
    ) -> Role {
        match scope.posting_role(tx, account) {
            AccountRole::Investment
                if self.securities.is_empty() || self.securities.iter().any(|s| s == commodity) =>
            {
                Role::Holding
            }
            AccountRole::Income => Role::Linked(self.category(account.as_str())),
            _ => Role::External,
        }
    }
}

// All consumers use the booked posting, its portfolio role and its actual
// settlement. No price lookup is needed to classify a transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Holding,
    Internal,
    External,
    Linked(&'static str),
    Outside,
}

#[derive(Clone)]
pub(super) struct Leg<'a> {
    pub(super) posting: &'a Posting,
    pub(super) units: Amount,
    pub(super) role: Role,
    pub(super) settlement: Option<Amount>,
    pub(super) index: usize,
    pub(super) related: Vec<usize>,
    pub(super) payments: Vec<Payment>,
    pub(super) derived_from: Option<usize>,
    movement: bool,
}

impl Leg<'_> {
    fn value_units(&self) -> &Amount {
        self.settlement.as_ref().unwrap_or(&self.units)
    }

    pub(super) fn unpriced_sale(&self) -> bool {
        self.role == Role::Holding
            && !self.movement
            && self.posting.cost.is_some()
            && self.units.number < Number::ZERO
            && self.settlement.is_none()
    }
}

/// Apply the boundary only after the transaction facts are complete.
pub(super) struct Selection<'a> {
    pub(super) request: &'a Request,
    pub(super) scope: &'a Scope,
    pub(super) rules: Rules<'a>,
    pub(super) grouped: bool,
}

impl Selection<'_> {
    pub(super) fn classify<'a>(&self, tx: &'a Transaction) -> Result<Vec<Leg<'a>>, String> {
        let (req, scope) = (self.request, self.scope);
        if tx.postings.iter().all(|p| {
            p.amount().is_some_and(|a| {
                req.role(scope, tx, &p.account, a.currency.as_str()) == Role::External
            })
        }) {
            return Ok(Vec::new());
        }
        self.rules
            .analyze(tx)?
            .project(req, scope, tx, self.rules.parent, self.grouped)
    }
}

impl<'a> Analysis<'a> {
    fn project(
        &self,
        req: &Request,
        scope: &Scope,
        tx: &Transaction,
        parent: &Scope,
        grouped: bool,
    ) -> Result<Vec<Leg<'a>>, String> {
        let facts = &self.facts;
        let mut legs: Vec<_> = facts
            .iter()
            .map(|l| {
                let role = req.role(scope, tx, &l.posting.account, l.units.currency.as_str());
                let settlement = if l.movement.is_some() {
                    None
                } else if role == Role::External && l.basis.is_some() {
                    l.basis.clone()
                } else if matches!(role, Role::Linked(_)) && !l.charge() {
                    None
                } else {
                    l.charge_payment.clone().or_else(|| l.execution.clone())
                };
                Leg {
                    posting: l.posting,
                    index: l.index,
                    related: l.related.clone(),
                    payments: l.payments.clone(),
                    derived_from: l.gain_for.filter(|_| l.derived),
                    units: l.units.clone(),
                    role,
                    settlement,
                    movement: l.movement.is_some(),
                }
            })
            .collect();

        // The engine expands linked principal and fee postings in pairs.
        // For ordinary in-kind movements the full matched set must be held.
        let mut crossing = BTreeSet::new();
        for (i, l) in facts.iter().enumerate() {
            if let Some(id) = l.movement
                && legs[i].role != Role::Holding
            {
                crossing.insert(id);
            }
        }
        for (i, l) in facts.iter().enumerate() {
            if let Some(id) = l.movement
                && !crossing.contains(&id)
            {
                legs[i].role = Role::Internal;
            }
        }
        if self.linked {
            for pair in legs.chunks_exact_mut(2) {
                if pair[0].role == Role::External
                    && matches!(pair[1].role, Role::External | Role::Linked(_))
                {
                    pair[0].role = Role::Outside;
                    pair[1].role = Role::Outside;
                }
            }
        }

        let mut sold = BTreeSet::new();
        let mut outside_sale = false;
        for (i, l) in facts.iter().enumerate().filter(|(_, l)| l.sale()) {
            if legs[i].role == Role::Holding {
                sold.insert(l.units.currency.clone());
            } else {
                outside_sale = true;
            }
        }
        if self.ambiguous_gains.iter().any(|pool| {
            let selected = pool
                .iter()
                .filter(|&&i| legs[i].role == Role::Holding)
                .count();
            selected != 0 && selected != pool.len()
        }) {
            return Err("ambiguous gain across selected and outside sales".into());
        }
        for (debits, charges) in &self.unresolved_charges {
            let held = debits
                .iter()
                .filter(|&&i| legs[i].role == Role::Holding)
                .count();
            if held > 0 && held < debits.len() {
                let kind = if facts.iter().any(|f| {
                    f.movement
                        .is_some_and(|j| facts[j].posting.account != f.posting.account)
                }) {
                    "transfer fee"
                } else {
                    "fee or tax"
                };
                return Err(format!(
                    "ambiguous {kind} funding for {}",
                    facts[debits[0]].units.currency
                ));
            }
            if held == 0 {
                for &i in debits.iter().chain(charges) {
                    legs[i].role = Role::Outside;
                }
            } else {
                for &i in charges {
                    if let Some(kind) = facts[i].category {
                        legs[i].role = Role::Linked(kind);
                    }
                }
            }
        }
        for (i, l) in facts.iter().enumerate() {
            if let Some(payer) = l.fee_payer {
                if matches!(legs[payer].role, Role::External | Role::Outside) {
                    legs[i].role = Role::Outside;
                    legs[payer].role = Role::Outside;
                } else if let Some(kind) = l.category {
                    legs[i].role = Role::Linked(kind);
                }
            } else if l.charge()
                && !l.payments.is_empty()
                && grouped
                && let Some(kind) = l.category
            {
                // A shared cost follows its investment payer. If an outside
                // bank funded the trade, use the sole receiving group.
                let payers = l
                    .payments
                    .iter()
                    .map(|p| p.source_posting)
                    .filter(|&j| {
                        parent.posting_role(tx, &facts[j].posting.account)
                            == AccountRole::Investment
                    })
                    .collect::<Vec<_>>();
                let held = |j: usize| matches!(legs[j].role, Role::Holding | Role::Internal);
                if !payers.is_empty() {
                    let count = payers.iter().filter(|&&j| held(j)).count();
                    if count > 0 && count < payers.len() {
                        return Err(format!("ambiguous {kind} funding across portfolio groups"));
                    }
                    legs[i].role = if count > 0 {
                        Role::Linked(kind)
                    } else {
                        Role::External
                    };
                } else if legs[i].role == Role::External
                    && legs.iter().enumerate().any(|(j, _)| held(j))
                    && facts.iter().enumerate().all(|(j, f)| {
                        held(j)
                            || parent.posting_role(tx, &f.posting.account)
                                != AccountRole::Investment
                    })
                {
                    legs[i].role = Role::Linked(kind);
                }
            }
            if let Some(j) = l.gain_for {
                if legs[j].role != Role::Holding {
                    legs[i].role = Role::External;
                } else if l.derived {
                    legs[i].role = Role::Linked("derived-gain");
                } else {
                    legs[i].role = Role::Linked("gain");
                }
            } else if legs[i].role == Role::Linked("gain") && outside_sale && sold.is_empty() {
                legs[i].role = Role::External;
            }
        }
        for pool in &self.exchanges {
            let cash_held = pool.fills.iter().any(|&i| legs[i].role == Role::Holding);
            let held_trade = pool.trade
                && pool
                    .funding
                    .iter()
                    .any(|(i, _)| legs[*i].role == Role::Holding && facts[*i].basis.is_some());
            if !cash_held && !held_trade {
                continue;
            }
            if !pool.trade
                && pool
                    .funding
                    .iter()
                    .any(|(i, _)| legs[*i].role == Role::Holding)
                && pool
                    .funding
                    .iter()
                    .any(|(i, _)| legs[*i].role == Role::External)
            {
                return Err(format!(
                    "ambiguous exchange settlement for {}",
                    facts[pool.fills[0]].weight().currency
                ));
            }
            // Keep each counterparty fill at its exact received amount.
            // Removing excluded fills from the combined funding gives the
            // selected principal even when individual executions differ.
            for &i in &pool.fills {
                if legs[i].role == Role::External {
                    legs[i].settlement = None;
                }
            }
            for (i, parts) in &pool.funding {
                if legs[*i].role != Role::External {
                    for part in parts {
                        legs[*i].payments.extend_from_slice(&part.payments);
                    }
                    continue;
                }
                let original = legs[*i].clone();
                for (n, part) in parts.iter().enumerate() {
                    let mut leg = original.clone();
                    leg.units.number *= &part.share;
                    leg.settlement = Some(part.amount.clone());
                    leg.related.extend_from_slice(&part.sources);
                    leg.payments.extend_from_slice(&part.payments);
                    if n == 0 {
                        legs[*i] = leg;
                    } else {
                        legs.push(leg);
                    }
                }
            }
        }
        // Close old exposure before adding the replacement basis.
        if !sold.is_empty() {
            legs.sort_by_key(|l| {
                l.role == Role::Holding
                    && !l.movement
                    && l.units.number > Number::ZERO
                    && sold.contains(&l.units.currency)
            });
        }
        // Ignore exact external offsets before asking for market prices.
        let mut outside = Holdings::new();
        for leg in legs.iter().filter(|l| l.role == Role::External) {
            let a = leg.value_units();
            *outside.entry(a.currency.to_string()).or_default() += &a.number;
        }
        for leg in &mut legs {
            if leg.role == Role::External && outside[leg.value_units().currency.as_str()].is_zero()
            {
                leg.role = Role::Outside;
            }
        }
        Ok(legs)
    }
}
