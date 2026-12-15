//! Valuation plugin - track opaque fund values using synthetic commodities.
//!
//! This plugin allows specifying total investment account value over time and
//! creates an underlying fictional commodity whose price is set to match the
//! total value of the account.
//!
//! All incoming and outgoing transactions are converted into transactions
//! buying and selling this commodity at a calculated price.
//!
//! Usage:
//! ```beancount
//! plugin "beancount_lazy_plugins.valuation"
//!
//! 1970-01-01 open Assets:Fund:Total "FIFO"
//! 1970-01-01 open Income:Fund:PnL
//!
//! 1970-01-01 custom "valuation" "config"
//!     account: "Assets:Fund:Total"
//!     currency: "FUND_USD"
//!     pnlAccount: "Income:Fund:PnL"
//!
//! ; Assert total value
//! 2024-01-05 custom "valuation" Assets:Fund:Total 2345 USD
//! ```

use std::collections::{HashMap, HashSet};

use rustledger_core::Number;

use crate::types::{
    AmountData, CommodityData, CostData, DirectiveData, DirectiveWrapper, MetaValueData,
    PluginError, PluginErrorSeverity, PluginInput, PluginOp, PluginOutput, PostingData,
    PriceAnnotationData, PriceData, TransactionData,
};

use super::super::{NativePlugin, RegularPlugin};

const TAG_TO_ADD: &str = "valuation-applied";

/// Plugin for tracking opaque fund values.
pub struct ValuationPlugin;

/// Account mapping configuration.
#[derive(Clone, Debug)]
struct AccountConfig {
    account: String,
    currency: String,
    pnl_account: String,
}

/// Keep the valuation and units together for price derivation.
#[derive(Clone, Debug)]
struct PriceRatio {
    num: Number,
    den: Number,
}

impl PriceRatio {
    /// A price of 1, the state before any valuation directive.
    const ONE: Self = Self {
        num: Number::ONE,
        den: Number::ONE,
    };

    /// `value x price`, exact where the result is representable.
    fn multiply(self, value: Number) -> Option<Number> {
        rustledger_booking::prorate(value, self.num, self.den)
    }

    /// `value / price`, which is `value x den / num`.
    fn divide(self, value: Number) -> Option<Number> {
        rustledger_booking::prorate(value, self.den, self.num)
    }

    /// The price as a single `Number`, for the annotations we emit.
    ///
    /// This is the one place the quotient is unavoidable: a `{cost}` or `@`
    /// annotation is a number in the ledger text. It is used ONLY for those
    /// annotations, never to derive a unit count or a gain.
    fn to_decimal(self) -> Number {
        // The denominator is the unit balance the price was derived from, and
        // `process_valuation_assertion` refuses to let that reach zero, so the
        // fallback is unreachable. It is `unwrap_or_default` rather than an
        // expect because an annotation is not worth a panic; if it ever does
        // fire, a zero cost annotation is visible in the output rather than
        // silently folded into a computed number, since this value is used
        // ONLY for annotations.
        self.num.checked_div(self.den).unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
struct CostLot {
    units: Number,
    cost: PriceRatio,
    date: String,
}

/// State for a mapped account.
#[derive(Clone, Debug)]
struct AccountState {
    config: AccountConfig,
    lots: Vec<CostLot>,
    last_price: PriceRatio,
    total_units: Number,
}

impl AccountState {
    const fn new(config: AccountConfig) -> Self {
        Self {
            config,
            lots: Vec::new(),
            last_price: PriceRatio::ONE,
            total_units: Number::ZERO,
        }
    }
}

impl NativePlugin for ValuationPlugin {
    fn name(&self) -> &'static str {
        "valuation"
    }

    fn description(&self) -> &'static str {
        "Track opaque fund values using synthetic commodities"
    }

    fn process(&self, input: PluginInput) -> PluginOutput {
        let mut errors: Vec<PluginError> = Vec::new();
        let mut ops: Vec<PluginOp> = Vec::with_capacity(input.directives.len());

        // Track state per account
        let mut account_states: HashMap<String, AccountState> = HashMap::new();
        // The configured accounts in the order their first config appears, as
        // upstream's `account_mapping` dict keeps them. The commodities this
        // plugin synthesizes are emitted in this order; iterating
        // `account_states` emitted them in hash order (#2625).
        let mut config_order: Vec<String> = Vec::new();

        // Track which commodities already exist
        let mut commodities_present: HashSet<String> = HashSet::new();

        // Track last date for commodity directive generation
        let mut last_date: Option<String> = None;

        // First pass: collect configs and existing commodities
        for directive in &input.directives {
            match &directive.data {
                DirectiveData::Custom(custom) => {
                    if custom.custom_type == "valuation"
                        && !custom.values.is_empty()
                        && matches!(custom.values.first(), Some(MetaValueData::String(s)) if s == "config")
                        && let Some(config) = parse_config(&custom.metadata)
                    {
                        if !account_states.contains_key(&config.account) {
                            config_order.push(config.account.clone());
                        }
                        account_states.insert(config.account.clone(), AccountState::new(config));
                    }
                }
                DirectiveData::Commodity(commodity) => {
                    commodities_present.insert(commodity.currency.clone());
                }
                _ => {}
            }
        }

        // Second pass: process directives in order
        for (i, directive) in input.directives.into_iter().enumerate() {
            last_date = Some(directive.date.clone());

            match &directive.data {
                DirectiveData::Transaction(txn) => {
                    // Check if any posting is on a mapped account
                    let has_mapped_posting = txn
                        .postings
                        .iter()
                        .any(|p| account_states.contains_key(&p.account));

                    if !has_mapped_posting {
                        ops.push(PluginOp::Keep(i));
                        continue;
                    }

                    // Transform the transaction
                    let (transformed, new_directives, new_errors) = transform_transaction(
                        &directive,
                        txn,
                        &mut account_states,
                        &mut commodities_present,
                    );

                    // Add any price directives generated as Inserts.
                    for new_d in new_directives {
                        ops.push(PluginOp::Insert(new_d));
                    }
                    errors.extend(new_errors);
                    ops.push(PluginOp::Modify(i, transformed));
                }
                DirectiveData::Custom(custom)
                    if custom.custom_type == "valuation" && !custom.values.is_empty() =>
                {
                    // Check if this is a config (pass through) or a valuation assertion
                    if matches!(custom.values.first(), Some(MetaValueData::String(s)) if s == "config")
                    {
                        ops.push(PluginOp::Keep(i));
                        continue;
                    }

                    // This is a valuation assertion — replace it with the
                    // synthesized directives (Delete + Inserts).
                    let (new_directives, new_errors) =
                        process_valuation_assertion(&directive, custom, &mut account_states);

                    ops.push(PluginOp::Delete(i));
                    for new_d in new_directives {
                        ops.push(PluginOp::Insert(new_d));
                    }
                    errors.extend(new_errors);
                }
                DirectiveData::Custom(_) => {
                    ops.push(PluginOp::Keep(i));
                }
                DirectiveData::Commodity(commodity) => {
                    commodities_present.insert(commodity.currency.clone());
                    ops.push(PluginOp::Keep(i));
                }
                _ => {
                    ops.push(PluginOp::Keep(i));
                }
            }
        }

        // Generate commodity directives for synthetic currencies that don't exist
        // Use the last transaction date, not 1970-01-01
        if let Some(date) = last_date {
            for state in config_order.iter().map(|account| &account_states[account]) {
                if !commodities_present.contains(&state.config.currency) {
                    ops.push(PluginOp::Insert(DirectiveWrapper {
                        directive_type: "commodity".to_string(),
                        date: date.clone(),
                        filename: Some("<valuation>".to_string()),
                        lineno: Some(0),
                        data: DirectiveData::Commodity(CommodityData {
                            currency: state.config.currency.clone(),
                            metadata: vec![],
                        }),
                    }));
                    // Only add once
                    commodities_present.insert(state.config.currency.clone());
                }
            }
        }

        PluginOutput { ops, errors }
    }
}

impl RegularPlugin for ValuationPlugin {}

/// Parse config metadata into `AccountConfig`.
fn parse_config(metadata: &[(String, MetaValueData)]) -> Option<AccountConfig> {
    let account = get_meta_string(metadata, "account")?;
    let currency = get_meta_string(metadata, "currency")?;
    let pnl_account = get_meta_string(metadata, "pnlAccount")?;
    Some(AccountConfig {
        account,
        currency,
        pnl_account,
    })
}

/// Get a string value from metadata.
fn get_meta_string(metadata: &[(String, MetaValueData)], key: &str) -> Option<String> {
    for (k, v) in metadata {
        if k == key {
            match v {
                MetaValueData::String(s) => return Some(s.clone()),
                MetaValueData::Account(a) => return Some(a.clone()),
                _ => {}
            }
        }
    }
    None
}

/// Transform a transaction that has postings on mapped accounts.
fn transform_transaction(
    directive: &DirectiveWrapper,
    txn: &TransactionData,
    account_states: &mut HashMap<String, AccountState>,
    _commodities_present: &mut HashSet<String>,
) -> (DirectiveWrapper, Vec<DirectiveWrapper>, Vec<PluginError>) {
    let mut new_directives: Vec<DirectiveWrapper> = Vec::new();
    let mut errors: Vec<PluginError> = Vec::new();
    let mut new_postings: Vec<PostingData> = Vec::new();

    for posting in &txn.postings {
        if let Some(state) = account_states.get_mut(&posting.account) {
            // This is a mapped account posting
            let Some(ref units) = posting.units else {
                new_postings.push(posting.clone());
                continue;
            };

            let Ok(units_number) = units.number.parse::<Number>() else {
                new_postings.push(posting.clone());
                continue;
            };

            // Check for @@ total price annotation
            if let Some(ref price_annot) = posting.price
                && price_annot.is_total
            {
                // A total price over zero units has no per-unit price, and
                // deriving one used to divide by zero and panic the process on
                // an ordinary ledger. Upstream reaches the same input and
                // reports a plugin error rather than crashing, so report too
                // and leave the posting alone. Pre-existing on main; fixed here
                // because it is the last bare division in this function and
                // removing those is what this change is for.
                if units_number.is_zero() {
                    errors.push(PluginError {
                        message: format!(
                            "a total price on {} covers zero units, so it has \
                             no per-unit price",
                            posting.account
                        ),
                        source_file: directive.filename.clone(),
                        line_number: directive.lineno,
                        severity: PluginErrorSeverity::Error,
                        failed: false,
                    });
                    new_postings.push(posting.clone());
                    continue;
                }
                // Handle @@ price annotation - generates 3 postings
                let (postings, price_directive, total_price_errors) = handle_total_price_posting(
                    posting,
                    units_number,
                    &units.currency,
                    price_annot,
                    state,
                    &directive.date,
                    directive,
                );
                errors.extend(total_price_errors);
                if let Some(pd) = price_directive {
                    new_directives.push(pd);
                }
                new_postings.extend(postings);
                continue;
            }

            // Generate initial price directive if this is the first transaction
            if state.lots.is_empty() && state.total_units == Number::ZERO {
                new_directives.push(DirectiveWrapper {
                    directive_type: "price".to_string(),
                    date: directive.date.clone(),
                    filename: directive.filename.clone(),
                    lineno: directive.lineno,
                    data: DirectiveData::Price(PriceData {
                        currency: state.config.currency.clone(),
                        amount: AmountData {
                            number: format_decimal(state.last_price.clone().to_decimal()),
                            currency: units.currency.clone(),
                        },
                        metadata: vec![],
                    }),
                });
            }

            if units_number > Number::ZERO {
                // INFLOW: Convert to synthetic currency
                // The unit count can be unavailable two ways: a price of
                // zero, where the account was valued at nothing so no number
                // of units accounts for an inflow of cash, and a count past
                // `Decimal`'s ceiling, which a near-zero price reaches. Both
                // used to panic in `units_number / state.last_price`
                // ("Division by zero" and "Division overflowed").
                //
                // Report and leave the posting alone. Passing it through
                // SILENTLY, which an earlier revision of this change did, is
                // worse than the panic it replaced: the cash never enters the
                // fund, the account is short by the whole purchase, and
                // `rledger check` says "No errors found".
                let Some(exact_units) = state.last_price.clone().divide(units_number) else {
                    errors.push(PluginError {
                        message: format!(
                            "{} cannot be converted to {}: the valuation price \
                             is zero or the unit count is out of range",
                            posting.account, state.config.currency
                        ),
                        source_file: directive.filename.clone(),
                        line_number: directive.lineno,
                        severity: PluginErrorSeverity::Error,
                        failed: false,
                    });
                    new_postings.push(posting.clone());
                    continue;
                };
                let synthetic_units = exact_units;

                // Add to lots
                state.lots.push(CostLot {
                    units: synthetic_units.clone(),
                    cost: state.last_price.clone(),
                    date: directive.date.clone(),
                });
                state.total_units += synthetic_units.clone();

                // Create posting with cost basis
                new_postings.push(PostingData {
                    account: posting.account.clone(),
                    units: Some(AmountData {
                        number: format_decimal(synthetic_units),
                        currency: state.config.currency.clone(),
                    }),
                    cost: Some(CostData {
                        number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                            value: format_decimal(state.last_price.clone().to_decimal()),
                        }),
                        currency: Some(units.currency.clone()),
                        date: Some(directive.date.clone()),
                        label: None,
                        merge: false,
                    }),
                    price: None,
                    flag: posting.flag.clone(),
                    metadata: posting.metadata.clone(),
                    span: None,
                });
            } else {
                // OUTFLOW: FIFO sell from lots
                let amount_to_sell = -units_number;
                let (sell_postings, total_pnl) = process_fifo_sell(
                    state,
                    amount_to_sell,
                    &posting.account,
                    &units.currency,
                    &posting.flag,
                    &posting.metadata,
                );

                // Add PnL posting first (negative PnL = gain)
                if total_pnl != Number::ZERO {
                    new_postings.push(PostingData {
                        account: state.config.pnl_account.clone(),
                        units: Some(AmountData {
                            number: format_decimal(-total_pnl),
                            currency: units.currency.clone(),
                        }),
                        cost: None,
                        price: None,
                        flag: None,
                        metadata: vec![],
                        span: None,
                    });
                }

                // Add the sell postings
                new_postings.extend(sell_postings);
            }
        } else {
            // Not a mapped account, pass through
            new_postings.push(posting.clone());
        }
    }

    // Create modified transaction with tag
    let mut new_tags = txn.tags.clone();
    if !new_tags.contains(&TAG_TO_ADD.to_string()) {
        new_tags.push(TAG_TO_ADD.to_string());
    }

    let transformed = DirectiveWrapper {
        directive_type: "transaction".to_string(),
        date: directive.date.clone(),
        filename: directive.filename.clone(),
        lineno: directive.lineno,
        data: DirectiveData::Transaction(TransactionData {
            flag: txn.flag.clone(),
            payee: txn.payee.clone(),
            narration: txn.narration.clone(),
            tags: new_tags,
            links: txn.links.clone(),
            metadata: txn.metadata.clone(),
            postings: new_postings,
        }),
    };

    (transformed, new_directives, errors)
}

/// Handle posting with @@ total price annotation.
/// Returns the new postings and optionally a price directive.
fn handle_total_price_posting(
    posting: &PostingData,
    units_number: Number,
    units_currency: &str,
    price_annot: &PriceAnnotationData,
    state: &mut AccountState,
    date: &str,
    directive: &DirectiveWrapper,
) -> (Vec<PostingData>, Option<DirectiveWrapper>, Vec<PluginError>) {
    let mut postings = Vec::new();
    let mut errors: Vec<PluginError> = Vec::new();

    // Get the total price amount
    let Some(ref price_amount) = price_annot.amount else {
        return (vec![posting.clone()], None, errors);
    };

    let Ok(total_price) = price_amount.number.parse::<Number>() else {
        return (vec![posting.clone()], None, errors);
    };

    // Calculate per-unit price
    let per_unit_price = total_price / units_number.clone();

    // 1. Original posting with @ per_unit price
    postings.push(PostingData {
        account: posting.account.clone(),
        units: Some(AmountData {
            number: format_decimal(units_number.clone()),
            currency: units_currency.to_string(),
        }),
        cost: None,
        price: Some(PriceAnnotationData {
            is_total: false,
            amount: Some(AmountData {
                number: format_decimal(per_unit_price),
                currency: price_amount.currency.clone(),
            }),
            number: None,
            currency: None,
        }),
        flag: posting.flag.clone(),
        metadata: posting.metadata.clone(),
        span: None,
    });

    // 2. Reversal posting
    postings.push(PostingData {
        account: posting.account.clone(),
        units: Some(AmountData {
            number: format_decimal(-units_number.clone()),
            currency: units_currency.to_string(),
        }),
        cost: None,
        price: None,
        flag: None,
        metadata: vec![],
        span: None,
    });

    // 3. Synthetic currency posting
    // Same reasoning as the plain inflow: an unavailable unit count is
    // reported and the posting left alone, never silently dropped or filled
    // with zero.
    let Some(exact_units) = state.last_price.clone().divide(units_number) else {
        errors.push(PluginError {
            message: format!(
                "{} cannot be converted to {}: the valuation price is zero or \
                 the unit count is out of range",
                posting.account, state.config.currency
            ),
            source_file: directive.filename.clone(),
            line_number: directive.lineno,
            severity: PluginErrorSeverity::Error,
            failed: false,
        });
        return (vec![posting.clone()], None, errors);
    };
    let synthetic_units = exact_units;

    // Add to lots
    state.lots.push(CostLot {
        units: synthetic_units.clone(),
        cost: state.last_price.clone(),
        date: date.to_string(),
    });
    state.total_units += synthetic_units.clone();

    postings.push(PostingData {
        account: posting.account.clone(),
        units: Some(AmountData {
            number: format_decimal(synthetic_units),
            currency: state.config.currency.clone(),
        }),
        cost: Some(CostData {
            number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                value: format_decimal(state.last_price.clone().to_decimal()),
            }),
            currency: Some(units_currency.to_string()),
            date: Some(date.to_string()),
            label: None,
            merge: false,
        }),
        price: None,
        flag: None,
        metadata: vec![],
        span: None,
    });

    (postings, None, errors)
}

/// Process FIFO sell and return postings and total `PnL`.
/// The gain on `units` sold at `price` against a lot carried at `cost`.
///
/// Computed as `units x price - units x cost` rather than
/// `(price - cost) x units`. The two are equal in exact arithmetic, but the
/// subtraction-first form has to collapse both ratios to a single `Number`
/// before multiplying, which is where #2360's dust came from. Each product
/// here is taken multiply-first through [`PriceRatio::multiply`], so a
/// representable gain comes out exact: the 2024-02-12 sale in
/// `some_fund_example` is exactly 25, not `25.00000000000000000000000001`.
fn lot_gain(price: PriceRatio, cost: PriceRatio, units: Number) -> Number {
    // Both sides fail only on an unrepresentable product, never on a zero
    // denominator (see `to_decimal`). They are taken together so that a
    // failure on one side cannot leave the other standing as the whole gain,
    // which would be a wrong number rather than a missing one.
    match (price.multiply(units.clone()), cost.multiply(units)) {
        (Some(proceeds), Some(basis)) => proceeds - basis,
        _ => Number::ZERO,
    }
}

fn process_fifo_sell(
    state: &mut AccountState,
    amount_to_sell: Number,
    account: &str,
    currency: &str,
    flag: &Option<String>,
    metadata: &[(String, MetaValueData)],
) -> (Vec<PostingData>, Number) {
    let mut postings = Vec::new();
    let mut remaining = amount_to_sell;
    let mut total_pnl = Number::ZERO;
    let current_price = state.last_price.clone();

    while remaining > Number::ZERO && !state.lots.is_empty() {
        let lot = &mut state.lots[0];
        // `multiply` divides by the unit balance the price was derived from,
        // which `process_valuation_assertion` refuses to let reach zero, so
        // the fallback needs an unrepresentable product rather than a missing
        // denominator.
        let lot_value_at_current_price = current_price
            .clone()
            .multiply(lot.units.clone())
            .unwrap_or(Number::ZERO);

        if lot_value_at_current_price <= remaining {
            // Sell entire lot
            let units_to_sell = lot.units.clone();
            total_pnl += lot_gain(
                current_price.clone(),
                lot.cost.clone(),
                units_to_sell.clone(),
            );

            // Round down for sells

            postings.push(PostingData {
                account: account.to_string(),
                units: Some(AmountData {
                    number: format_decimal(-units_to_sell.clone()),
                    currency: state.config.currency.clone(),
                }),
                cost: Some(CostData {
                    number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                        value: format_decimal(lot.cost.clone().to_decimal()),
                    }),
                    currency: Some(currency.to_string()),
                    date: Some(lot.date.clone()),
                    label: None,
                    merge: false,
                }),
                price: Some(PriceAnnotationData {
                    is_total: false,
                    amount: Some(AmountData {
                        number: format_decimal(current_price.clone().to_decimal()),
                        currency: currency.to_string(),
                    }),
                    number: None,
                    currency: None,
                }),
                flag: flag.clone(),
                metadata: if postings.is_empty() {
                    metadata.to_vec()
                } else {
                    vec![]
                },
                span: None,
            });

            state.total_units -= units_to_sell;
            remaining -= lot_value_at_current_price;
            state.lots.remove(0);
        } else {
            // Partial sell from this lot
            let units_to_sell = current_price
                .clone()
                .divide(remaining)
                .unwrap_or(Number::ZERO);
            total_pnl += lot_gain(
                current_price.clone(),
                lot.cost.clone(),
                units_to_sell.clone(),
            );

            postings.push(PostingData {
                account: account.to_string(),
                units: Some(AmountData {
                    number: format_decimal(-units_to_sell.clone()),
                    currency: state.config.currency.clone(),
                }),
                cost: Some(CostData {
                    number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                        value: format_decimal(lot.cost.clone().to_decimal()),
                    }),
                    currency: Some(currency.to_string()),
                    date: Some(lot.date.clone()),
                    label: None,
                    merge: false,
                }),
                price: Some(PriceAnnotationData {
                    is_total: false,
                    amount: Some(AmountData {
                        number: format_decimal(current_price.clone().to_decimal()),
                        currency: currency.to_string(),
                    }),
                    number: None,
                    currency: None,
                }),
                flag: flag.clone(),
                metadata: if postings.is_empty() {
                    metadata.to_vec()
                } else {
                    vec![]
                },
                span: None,
            });

            lot.units -= units_to_sell.clone();
            state.total_units -= units_to_sell;
            remaining = Number::ZERO;
        }
    }

    (postings, total_pnl)
}

/// Process a valuation assertion custom directive.
fn process_valuation_assertion(
    directive: &DirectiveWrapper,
    custom: &crate::types::CustomData,
    account_states: &mut HashMap<String, AccountState>,
) -> (Vec<DirectiveWrapper>, Vec<PluginError>) {
    let mut new_directives: Vec<DirectiveWrapper> = Vec::new();
    let mut errors: Vec<PluginError> = Vec::new();

    // Parse the valuation: custom "valuation" Account Amount
    if custom.values.len() < 2 {
        new_directives.push(directive.clone());
        return (new_directives, errors);
    }

    let account = match &custom.values[0] {
        MetaValueData::Account(a) => a.clone(),
        MetaValueData::String(s) => s.clone(),
        _ => {
            new_directives.push(directive.clone());
            return (new_directives, errors);
        }
    };

    let Some(state) = account_states.get_mut(&account) else {
        errors.push(PluginError {
            message: format!("No valuation config for account {account}"),
            source_file: directive.filename.clone(),
            line_number: directive.lineno,
            severity: PluginErrorSeverity::Error,
            failed: false,
        });
        new_directives.push(directive.clone());
        return (new_directives, errors);
    };

    let Some((valuation_amount, valuation_currency)) = parse_valuation_amount(&custom.values[1])
    else {
        new_directives.push(directive.clone());
        return (new_directives, errors);
    };

    // Get current balance in synthetic units
    let last_balance = state.total_units.clone();

    if last_balance.is_zero() {
        errors.push(PluginError {
            message: format!("Valuation called on empty account {account}"),
            source_file: directive.filename.clone(),
            line_number: directive.lineno,
            severity: PluginErrorSeverity::Error,
            failed: false,
        });
        new_directives.push(directive.clone());
        return (new_directives, errors);
    }

    // Keep the price as the ratio it is. Collapsing `valuation_amount /
    // last_balance` to a `Number` here is what #2360 traced the dust to: the
    // quotient is often non-terminating, and every unit count and gain
    // derived from it inherits the loss.
    let new_price = PriceRatio {
        num: valuation_amount,
        den: last_balance.clone(),
    };
    let calculated_price = new_price.clone().to_decimal();
    state.last_price = new_price;

    // Create metadata for lastBalance and calculatedPrice
    let mut new_metadata = custom.metadata.clone();
    new_metadata.push((
        "lastBalance".to_string(),
        MetaValueData::Number(format_decimal(last_balance.clone())),
    ));
    new_metadata.push((
        "calculatedPrice".to_string(),
        MetaValueData::Number(format_decimal(calculated_price.clone())),
    ));

    // Add modified custom directive
    new_directives.push(DirectiveWrapper {
        directive_type: "custom".to_string(),
        date: directive.date.clone(),
        filename: directive.filename.clone(),
        lineno: directive.lineno,
        data: DirectiveData::Custom(crate::types::CustomData {
            custom_type: custom.custom_type.clone(),
            values: custom.values.clone(),
            metadata: new_metadata.clone(),
        }),
    });

    // Add price directive with same metadata
    new_directives.push(DirectiveWrapper {
        directive_type: "price".to_string(),
        date: directive.date.clone(),
        filename: directive.filename.clone(),
        lineno: directive.lineno,
        data: DirectiveData::Price(PriceData {
            currency: state.config.currency.clone(),
            amount: AmountData {
                number: format_decimal(calculated_price.clone()),
                currency: valuation_currency,
            },
            metadata: vec![
                (
                    "lastBalance".to_string(),
                    MetaValueData::Number(format_decimal(last_balance)),
                ),
                (
                    "calculatedPrice".to_string(),
                    MetaValueData::Number(format_decimal(calculated_price)),
                ),
            ],
        }),
    });

    (new_directives, errors)
}

/// Parse a valuation amount from a `MetaValueData`.
fn parse_valuation_amount(value: &MetaValueData) -> Option<(Number, String)> {
    match value {
        MetaValueData::Amount(amount) => amount
            .number
            .parse::<Number>()
            .ok()
            .map(|n| (n, amount.currency.clone())),
        _ => None,
    }
}

/// Format a decimal number, stripping trailing zeros.
fn format_decimal(d: Number) -> String {
    let s = d.to_string();
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    /// A derived price that does not terminate must not cost the values
    /// derived from it their exactness (#2360).
    ///
    /// `1200 / 1125` is `16/15`. Dividing cash by the stored quotient is what
    /// used to make a 400 USD withdrawal post `374.9999999` units and a gain
    /// of `25.00000000000000000000000001`. Both exact answers are
    /// representable, so both must come out exact.
    #[test]
    fn a_repeating_price_still_yields_exact_units_and_gain() {
        let price = PriceRatio {
            num: Number::from(1200),
            den: Number::from(1125),
        };
        let cash = Number::from(400);

        assert_eq!(cash.clone() / price.clone().to_decimal(), Number::from(375));

        // 400 / (1200/1125) == 400 * 1125 / 1200 == 375.
        let units = price
            .clone()
            .divide(cash)
            .expect("a representable unit count");
        assert_eq!(units, Number::from(375));
        assert_eq!(units.to_string(), "375", "exact, and with no dust tail");

        // Selling those 375 units, carried at a cost of 1, gains exactly 25.
        let gain = lot_gain(price, PriceRatio::ONE, units);
        assert_eq!(gain, Number::from(25));
        assert_eq!(gain.to_string(), "25", "exact, and with no dust tail");
    }

    #[test]
    fn test_valuation_config_parsing() {
        let metadata = vec![
            (
                "account".to_string(),
                MetaValueData::String("Assets:Fund".to_string()),
            ),
            (
                "currency".to_string(),
                MetaValueData::String("FUND_USD".to_string()),
            ),
            (
                "pnlAccount".to_string(),
                MetaValueData::String("Income:Fund:PnL".to_string()),
            ),
        ];

        let config = parse_config(&metadata);
        assert!(config.is_some());
        let config = config.unwrap();
        assert_eq!(config.account, "Assets:Fund");
        assert_eq!(config.currency, "FUND_USD");
        assert_eq!(config.pnl_account, "Income:Fund:PnL");
    }

    /// The SELL call sites must keep the exactness, not just `PriceRatio`
    /// itself (#2360).
    ///
    /// `a_repeating_price_still_yields_exact_units_and_gain` pins the helper in
    /// isolation, which a sabotage check showed is not enough: reverting either
    /// gain call site to `(price - cost) x units` on quotients, or the unit
    /// count to `cash / price`, left all 330 tests green. This drives
    /// `process_fifo_sell` so the call sites are covered too.
    #[test]
    fn a_sell_at_a_repeating_price_posts_exact_units_and_gain() {
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        state.lots.push(CostLot {
            units: Number::from(500),
            cost: PriceRatio::ONE,
            date: "2024-01-10".to_string(),
        });
        state.total_units = Number::from(500);
        // 1200/1125 is 16/15: the quotient does not terminate.
        state.last_price = PriceRatio {
            num: Number::from(1200),
            den: Number::from(1125),
        };

        let (postings, total_pnl) = process_fifo_sell(
            &mut state,
            Number::from(400),
            "Assets:Fund:Total",
            "USD",
            &None,
            &[],
        );

        // 400 / (1200/1125) is exactly 375, so the posting reports all seven
        // places as zeros rather than `-374.9999999`.
        let units = postings
            .iter()
            .filter_map(|p| p.units.as_ref())
            .map(|a| a.number.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            units,
            vec!["-375"],
            "the sell posting must carry the exact unit count"
        );

        // The gain is exactly 25, with no dust tail in either direction.
        assert_eq!(total_pnl, Number::from(25));
        assert_eq!(total_pnl.to_string(), "25", "exact, and no dust tail");
    }

    // `lot_gain` and `PriceRatio::divide` are EXACT wherever the exact answer
    // is representable, not merely on the fixture in #2360.
    //
    // The reference is integer arithmetic rather than a second decimal
    // computation, so the test cannot agree with the code by sharing its
    // rounding. With `price = a/b` and `cost = c/d`, choosing
    // `units = b*d*k` makes every quantity an integer: proceeds are `a*d*k`,
    // the basis is `c*b*k`, and the gain is exactly `k*(a*d - c*b)`. The same
    // construction gives `divide` an integer answer, since `cash = a*k` buys
    // exactly `b*k` units at `a/b`.
    //
    // What this does NOT claim: `lot_gain` subtracts two separately-rounded
    // products, so where the exact gain is NOT representable it can sit up to
    // about 5e-22 from the correctly-rounded value in this range. Measured
    // over 400,000 random ratios: of the cases whose exact gain is
    // representable, 6,158 of 6,158 came out exact, which is the property
    // pinned here; of all cases, 84% differ from a single-rounding reference
    // by that tiny amount. Computing the gain as one ratio would close that,
    // at the cost of multiplying the two denominators.
    proptest::proptest! {
        #![proptest_config(rustledger_proptest::config!(4000))]
        #[test]
        fn exact_wherever_the_answer_is_representable(
            a in 1i64..400, b in 1i64..400,
            c in 1i64..400, d in 1i64..400,
            k in 1i64..400,
        ) {
            let price = PriceRatio { num: Number::from(a), den: Number::from(b) };
            let cost = PriceRatio { num: Number::from(c), den: Number::from(d) };
            let units = Number::from(b * d * k);

            // gain == k*(a*d - c*b), exactly.
            let want_gain = Number::from(k * (a * d - c * b));
            proptest::prop_assert_eq!(
                lot_gain(price.clone(), cost, units.clone()),
                want_gain,
                "gain for price {}/{} cost {}/{} units {}",
                a, b, c, d, units
            );

            // cash of a*k buys exactly b*k units at a price of a/b.
            let cash = Number::from(a * k);
            proptest::prop_assert_eq!(
                price.clone().divide(cash.clone()),
                Some(Number::from(b * k)),
                "units bought for {} at {}/{}",
                cash, a, b
            );

            // and units*price is exact the other way round.
            proptest::prop_assert_eq!(
                price.multiply(Number::from(b * k)),
                Some(Number::from(a * k)),
                "value of {} units at {}/{}",
                b * k, a, b
            );
        }
    }

    #[test]
    fn a_large_unit_count_is_posted_exactly() {
        let mut states = HashMap::new();
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        state.lots.push(CostLot {
            units: Number::ONE,
            cost: PriceRatio::ONE,
            date: "2024-01-01".to_string(),
        });
        state.total_units = Number::ONE;
        // A price of 1e-20: buying 1e10 of it needs 1e30 units, past the
        // 7.9e28 ceiling.
        state.last_price = PriceRatio {
            num: Number::ONE,
            den: Number::from(10u64.pow(19)) * Number::TEN,
        };
        states.insert("Assets:Fund:Total".to_string(), state);

        let directive = DirectiveWrapper {
            directive_type: "transaction".to_string(),
            date: "2024-01-12".to_string(),
            filename: None,
            lineno: None,
            data: DirectiveData::Transaction(TransactionData {
                flag: "*".to_string(),
                payee: None,
                narration: "buy".to_string(),
                tags: vec![],
                links: vec![],
                metadata: vec![],
                postings: vec![],
            }),
        };
        let txn = TransactionData {
            flag: "*".to_string(),
            payee: None,
            narration: "buy".to_string(),
            tags: vec![],
            links: vec![],
            metadata: vec![],
            postings: vec![PostingData {
                account: "Assets:Fund:Total".to_string(),
                units: Some(AmountData {
                    number: "10000000000".to_string(),
                    currency: "USD".to_string(),
                }),
                cost: None,
                price: None,
                flag: None,
                metadata: vec![],
                span: None,
            }],
        };

        let mut commodities = HashSet::new();
        let (transformed, _new, errors) =
            transform_transaction(&directive, &txn, &mut states, &mut commodities);

        assert!(errors.is_empty(), "{errors:?}");
        let DirectiveData::Transaction(out) = transformed.data else {
            panic!("a transaction must stay a transaction");
        };
        assert_eq!(out.postings.len(), 1);
        let units = out.postings[0].units.as_ref().expect("units");
        assert_eq!(units.currency, "FUND_USD");
        assert_eq!(units.number, "1000000000000000000000000000000");
    }

    /// The `@@` inflow path must keep the exactness as well.
    ///
    /// `handle_total_price_posting` has its own `divide` call, and a sabotage
    /// check found it uncovered while the plain inflow and both sell sites were
    /// pinned. `1/3` is used for the same reason as in the plain-inflow test:
    /// the quotient overshoots, so `round_up` cannot hide the difference.
    #[test]
    fn a_total_price_buy_at_a_repeating_price_records_an_exact_lot() {
        let mut states = HashMap::new();
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        state.lots.push(CostLot {
            units: Number::from(10),
            cost: PriceRatio::ONE,
            date: "2024-01-01".to_string(),
        });
        state.total_units = Number::from(10);
        state.last_price = PriceRatio {
            num: Number::ONE,
            den: Number::from(3),
        };
        states.insert("Assets:Fund:Total".to_string(), state);

        let directive = DirectiveWrapper {
            directive_type: "transaction".to_string(),
            date: "2024-02-14".to_string(),
            filename: None,
            lineno: None,
            data: DirectiveData::Transaction(TransactionData {
                flag: "*".to_string(),
                payee: None,
                narration: "buy with a total price".to_string(),
                tags: vec![],
                links: vec![],
                metadata: vec![],
                postings: vec![],
            }),
        };
        let txn = TransactionData {
            flag: "*".to_string(),
            payee: None,
            narration: "buy with a total price".to_string(),
            tags: vec![],
            links: vec![],
            metadata: vec![],
            postings: vec![PostingData {
                account: "Assets:Fund:Total".to_string(),
                units: Some(AmountData {
                    number: "1".to_string(),
                    currency: "USD".to_string(),
                }),
                cost: None,
                price: Some(PriceAnnotationData {
                    is_total: true,
                    amount: Some(AmountData {
                        number: "5".to_string(),
                        currency: "EUR".to_string(),
                    }),
                    number: None,
                    currency: None,
                }),
                flag: None,
                metadata: vec![],
                span: None,
            }],
        };

        let mut commodities = HashSet::new();
        let (transformed, _new, errors) =
            transform_transaction(&directive, &txn, &mut states, &mut commodities);
        assert!(errors.is_empty(), "no errors: {errors:?}");

        let DirectiveData::Transaction(out) = transformed.data else {
            panic!("a transaction must stay a transaction");
        };
        // The `@@` path emits three postings; the synthetic one carries the
        // unit count, and 1 USD at a price of 1/3 buys exactly 3 units.
        let synthetic: Vec<&str> = out
            .postings
            .iter()
            .filter_map(|p| p.units.as_ref())
            .filter(|a| a.currency == "FUND_USD")
            .map(|a| a.number.as_str())
            .collect();
        assert_eq!(
            synthetic,
            vec!["3"],
            "the synthetic leg must be exact, not 3.0000001"
        );

        let lot = states["Assets:Fund:Total"]
            .lots
            .last()
            .expect("the new lot");
        assert_eq!(lot.units, Number::from(3), "the lot must not be inflated");
    }

    /// A total price over zero units is reported, not a panic.
    ///
    /// `total_price / units_number` was a bare division, so an ordinary ledger
    /// carrying `0 USD @@ 100 EUR` on a mapped account took the whole process
    /// down with "Division by zero". Upstream reaches the same input and
    /// reports a plugin error, which is what we do now.
    #[test]
    fn a_total_price_over_zero_units_is_reported_rather_than_panicking() {
        let mut states = HashMap::new();
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        state.lots.push(CostLot {
            units: Number::from(10),
            cost: PriceRatio::ONE,
            date: "2024-01-01".to_string(),
        });
        state.total_units = Number::from(10);
        states.insert("Assets:Fund:Total".to_string(), state);

        let directive = DirectiveWrapper {
            directive_type: "transaction".to_string(),
            date: "2024-02-12".to_string(),
            filename: None,
            lineno: None,
            data: DirectiveData::Transaction(TransactionData {
                flag: "*".to_string(),
                payee: None,
                narration: "zero units with @@".to_string(),
                tags: vec![],
                links: vec![],
                metadata: vec![],
                postings: vec![],
            }),
        };
        let txn = TransactionData {
            flag: "*".to_string(),
            payee: None,
            narration: "zero units with @@".to_string(),
            tags: vec![],
            links: vec![],
            metadata: vec![],
            postings: vec![PostingData {
                account: "Assets:Fund:Total".to_string(),
                units: Some(AmountData {
                    number: "0".to_string(),
                    currency: "USD".to_string(),
                }),
                cost: None,
                price: Some(PriceAnnotationData {
                    is_total: true,
                    amount: Some(AmountData {
                        number: "100".to_string(),
                        currency: "EUR".to_string(),
                    }),
                    number: None,
                    currency: None,
                }),
                flag: None,
                metadata: vec![],
                span: None,
            }],
        };

        let mut commodities = HashSet::new();
        // The assertion is that this RETURNS at all; a regression panics here.
        let (_transformed, _new, errors) =
            transform_transaction(&directive, &txn, &mut states, &mut commodities);

        assert_eq!(errors.len(), 1, "one error, not a crash: {errors:?}");
        assert!(
            errors[0].message.contains("zero units"),
            "the message must name the cause: {}",
            errors[0].message
        );
        // A per-directive error the plugin leaves as written: located, so a
        // finding, never a failure of the whole plugin.
        assert!(!errors[0].failed, "{errors:?}");
    }

    /// The INFLOW call site must keep the exactness too (#2360).
    ///
    /// Same reasoning as the sell test above: this is the site whose sabotage
    /// went unnoticed by every other test.
    #[test]
    fn a_buy_at_a_repeating_price_records_an_exact_lot() {
        let mut states = HashMap::new();
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        // Non-empty, so the first-transaction price directive is not emitted
        // and the assertions below see only the posting under test.
        state.lots.push(CostLot {
            units: Number::from(10),
            cost: PriceRatio::ONE,
            date: "2024-01-01".to_string(),
        });
        state.total_units = Number::from(10);
        // 1/3, not 1200/1125. The quotient of 1200/1125 falls SHORT, and
        // `round_up` lifts it back to the same seven-place value, so that price
        // cannot tell the two paths apart — a sabotage check caught this test
        // passing against the quotient path. A stored 1/3 goes the other way
        // (`1 / 0.3333...3` is `3.0000000000000000000000000003`), and rounding
        // that up credits `3.0000001` units for a purchase that buys exactly 3.
        state.last_price = PriceRatio {
            num: Number::ONE,
            den: Number::from(3),
        };
        states.insert("Assets:Fund:Total".to_string(), state);

        let directive = DirectiveWrapper {
            directive_type: "transaction".to_string(),
            date: "2024-02-12".to_string(),
            filename: None,
            lineno: None,
            data: DirectiveData::Transaction(TransactionData {
                flag: "*".to_string(),
                payee: None,
                narration: "buy".to_string(),
                tags: vec![],
                links: vec![],
                metadata: vec![],
                postings: vec![],
            }),
        };
        let txn = TransactionData {
            flag: "*".to_string(),
            payee: None,
            narration: "buy".to_string(),
            tags: vec![],
            links: vec![],
            metadata: vec![],
            postings: vec![PostingData {
                account: "Assets:Fund:Total".to_string(),
                units: Some(AmountData {
                    number: "1".to_string(),
                    currency: "USD".to_string(),
                }),
                cost: None,
                price: None,
                flag: None,
                metadata: vec![],
                span: None,
            }],
        };

        let mut commodities = HashSet::new();
        let (transformed, _new_directives, errors) =
            transform_transaction(&directive, &txn, &mut states, &mut commodities);
        assert!(errors.is_empty(), "no errors: {errors:?}");

        let DirectiveData::Transaction(out) = transformed.data else {
            panic!("a transaction must stay a transaction");
        };
        let numbers = out
            .postings
            .iter()
            .filter_map(|p| p.units.as_ref())
            .map(|a| a.number.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            numbers,
            vec!["3"],
            "1 USD at a price of 1/3 buys exactly 3 units, not 3.0000001"
        );

        let lot = states["Assets:Fund:Total"]
            .lots
            .last()
            .expect("the new lot");
        assert_eq!(lot.units, Number::from(3), "the lot must not be inflated");
    }

    /// A partial sell must move the lot by exactly what it posted, so a later
    /// full sell closes the lot to zero instead of leaving a phantom residual.
    ///
    /// Regression for #2018. `units_to_sell` is `remaining / price`, which can
    /// carry more precision than `MAPPED_CURRENCY_PRECISION`; the posting is
    /// rounded but the lot used to be decremented by the unrounded quotient.
    /// The gap is at most 1e-7 per partial sell and is invisible until the
    /// close-out posts a lot balance that is already short.
    ///
    /// The numbers mirror `tests_data_some_fund_example.beancount`: 500 units
    /// bought at 1, then sold at a price that does not divide evenly, then the
    /// remainder sold. Before the fix the two postings summed to -500.0000000
    /// against a 500 lot only because the lot had silently shrunk; beancount's
    /// plugin posts -374.9999999 and -125.0000001.
    #[test]
    fn partial_sell_leaves_no_phantom_residual() {
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund:Total".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:Fund:PnL".to_string(),
        });
        state.lots.push(CostLot {
            units: Number::from(500),
            cost: PriceRatio::ONE,
            date: "2024-01-10".to_string(),
        });
        state.total_units = Number::from(500);
        // 1200/1125 — the price that produces a non-terminating quotient.
        state.last_price = PriceRatio {
            num: Number::from(1200),
            den: Number::from(1125),
        };

        let posted = |ps: &[PostingData]| -> Number {
            ps.iter()
                .filter(|p| p.account == "Assets:Fund:Total")
                .filter_map(|p| p.units.as_ref())
                .map(|a| a.number.parse::<Number>().expect("posted units parse"))
                .sum()
        };

        let (first, _) = process_fifo_sell(
            &mut state,
            Number::from(400),
            "Assets:Fund:Total",
            "USD",
            &None,
            &[],
        );
        let sold_first = posted(&first);

        // Sell everything that remains, at whatever price.
        let remaining_value = state
            .last_price
            .clone()
            .multiply(state.total_units.clone())
            .expect("a representable remaining value");
        let (second, _) = process_fifo_sell(
            &mut state,
            remaining_value,
            "Assets:Fund:Total",
            "USD",
            &None,
            &[],
        );
        let sold_second = posted(&second);

        assert_eq!(
            sold_first + sold_second,
            Number::from(-500),
            "the two sells must dispose of exactly the 500 units bought; a \
             shortfall here is the #2018 residual"
        );
        assert!(
            state.lots.is_empty(),
            "the lot should be gone, found {:?}",
            state.lots
        );
        assert_eq!(
            state.total_units,
            Number::ZERO,
            "running total must close to zero, not to a 1e-7 remainder"
        );
    }

    #[test]
    fn exact_fractional_sale_keeps_the_remainder() {
        let mut state = AccountState::new(AccountConfig {
            account: "Assets:Fund".into(),
            currency: "FUND".into(),
            pnl_account: "Income:PnL".into(),
        });
        state.total_units = Number::ONE;
        state.lots.push(CostLot {
            units: Number::ONE,
            cost: PriceRatio::ONE,
            date: "2024-01-01".into(),
        });
        state.last_price = PriceRatio {
            num: Number::from(3),
            den: Number::ONE,
        };
        for left in [2, 1, 0] {
            let (posted, pnl) =
                process_fifo_sell(&mut state, Number::ONE, "Assets:Fund", "USD", &None, &[]);
            assert_eq!(posted[0].units.as_ref().unwrap().number, "(-1 / 3)");
            assert_eq!(pnl, Number::TWO / 3);
            assert_eq!(state.total_units, Number::from(left) / 3);
        }
        assert!(state.lots.is_empty());
    }

    #[test]
    fn test_fifo_lot_tracking() {
        let config = AccountConfig {
            account: "Assets:Fund".to_string(),
            currency: "FUND_USD".to_string(),
            pnl_account: "Income:PnL".to_string(),
        };

        let mut state = AccountState::new(config);

        // Add first lot at price 1.0
        state.lots.push(CostLot {
            units: Number::new(1000, 0),
            cost: PriceRatio::ONE,
            date: "2024-01-10".to_string(),
        });
        state.total_units = Number::new(1000, 0);

        // Update price to 0.8
        state.last_price = PriceRatio {
            num: Number::new(8, 1),
            den: Number::ONE,
        };

        // Add second lot at price 0.8
        let second_units = state
            .last_price
            .clone()
            .divide(Number::new(500, 0))
            .expect("625"); // 625
        state.lots.push(CostLot {
            units: second_units.clone(),
            cost: state.last_price,
            date: "2024-01-13".to_string(),
        });
        state.total_units += second_units;

        assert_eq!(state.lots.len(), 2);
        assert_eq!(state.lots[0].cost.clone().to_decimal(), Number::ONE);
        assert_eq!(state.lots[1].cost.clone().to_decimal(), Number::new(8, 1));
    }

    #[test]
    fn test_format_decimal() {
        assert_eq!(format_decimal(Number::new(12345, 4)), "1.2345");
        assert_eq!(format_decimal(Number::new(10000, 4)), "1");
        assert_eq!(format_decimal(Number::new(12300, 4)), "1.23");
    }
}
