//! Validate that reducing postings use the average cost for accounts
//! opened with the NONE booking method.

use crate::types::{DirectiveData, PluginError, PluginInput, PluginOp, PluginOutput};

use super::super::{NativePlugin, RegularPlugin};
use super::utils::at_entry;
use rustledger_core::Number;

/// Plugin that validates reducing postings against the running average cost
/// for accounts opened with the `NONE` booking method.
///
/// When an account is opened with `NONE` booking, the ledger author is responsible
/// for lot matching. This check compares the exact running average.
#[derive(Default)]
pub struct CheckAverageCostPlugin;
impl CheckAverageCostPlugin {
    /// Require an exact average.
    pub const fn new() -> Self {
        Self
    }
}

impl NativePlugin for CheckAverageCostPlugin {
    fn name(&self) -> &'static str {
        "check_average_cost"
    }

    fn description(&self) -> &'static str {
        "Validate reducing postings match average cost"
    }

    fn process(&self, input: PluginInput) -> PluginOutput {
        use rustledger_core::Number;
        use std::collections::{HashMap, HashSet};

        let keep = || (0..input.directives.len()).map(PluginOp::Keep).collect();
        if input
            .config
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return PluginOutput {
                ops: keep(),
                errors: vec![
                    PluginError::error(
                        "check_average_cost requires exact costs and accepts no tolerance",
                    )
                    .mark_failed(),
                ],
            };
        }

        // First pass: collect accounts opened with the NONE booking method.
        // Only these accounts are subject to the average-cost check — see the
        // type-level docstring and issue #907 for rationale.
        let none_booking_accounts: HashSet<&str> = input
            .directives
            .iter()
            .filter_map(|w| match &w.data {
                DirectiveData::Open(o) => o
                    .booking
                    .as_deref()
                    .filter(|b| b.eq_ignore_ascii_case("NONE"))
                    .map(|_| o.account.as_str()),
                _ => None,
            })
            .collect();

        // The account's inventory, as beancount keeps it: per (account,
        // currency, cost currency), its lots, every posting added at the cost
        // it was booked at, a reduction included. Under NONE booking a sale
        // is a negative lot at its own cost, so the average after it is the
        // average of what the account actually holds (#2600: rledger removed
        // a sale at the average cost instead, and its average drifted from
        // the ledger's from the first off-average sale on).
        let mut inventory: HashMap<(&str, &str, &str), Vec<Lot>> = HashMap::new();

        let mut errors = Vec::new();

        for wrapper in &input.directives {
            let DirectiveData::Transaction(txn) = &wrapper.data else {
                continue;
            };
            for posting in &txn.postings {
                // Only process accounts opened with NONE booking (issue #907).
                if !none_booking_accounts.contains(posting.account.as_str()) {
                    continue;
                }
                // Only postings held at cost. (beancount's own plugin fails
                // outright on a reduction without one.)
                let (Some(units), Some(cost)) = (&posting.units, &posting.cost) else {
                    continue;
                };
                let Some(cost_currency) = &cost.currency else {
                    continue;
                };
                let Ok(units_num) = units.number.parse::<Number>() else {
                    continue;
                };
                // A posting of no units changes nothing (and has no per-unit
                // cost to derive from a total).
                if units_num.is_zero() {
                    continue;
                }
                let cost_number = match &cost.number {
                    Some(rustledger_plugin_types::CostNumberData::PerUnitFromTotal {
                        total,
                        ..
                    }) => total
                        .parse::<Number>()
                        .ok()
                        .and_then(|t| t.checked_div(units_num.abs())),
                    other => other
                        .as_ref()
                        .and_then(|cn| cn.per_unit())
                        .and_then(|n| n.parse().ok()),
                };
                let Some(cost_number) = cost_number else {
                    continue;
                };

                let key = (
                    posting.account.as_str(),
                    units.currency.as_str(),
                    cost_currency.as_str(),
                );
                let lots = inventory.entry(key).or_default();

                // A reduction is checked against the average before it, when
                // the account holds any (beancount skips a zero total).
                if units_num.is_sign_negative()
                    && let Some(average) = average_cost(lots)
                {
                    if average != cost_number {
                        errors.push(at_entry(
                            PluginError::error(format!(
                                "Cost basis on reducing posting is too far from the average cost ({} vs. {})",
                                cost_number,
                                average
                            )),
                            wrapper,
                        ));
                    }
                }

                add_position(
                    lots,
                    Lot {
                        cost: cost_number,
                        date: cost.date.clone(),
                        label: cost.label.clone(),
                        units: units_num,
                    },
                );
            }
        }

        PluginOutput {
            ops: keep(),
            errors,
        }
    }
}

/// One lot of a beancount inventory.
struct Lot {
    cost: Number,
    date: Option<String>,
    label: Option<String>,
    units: Number,
}

/// `Inventory.add_position`: the units join the lot of the same cost, date
/// and label, which goes when it reaches zero; else they are a new lot.
fn add_position(lots: &mut Vec<Lot>, lot: Lot) {
    if let Some(i) = lots
        .iter()
        .position(|l| l.cost == lot.cost && l.date == lot.date && l.label == lot.label)
    {
        let units = &lots[i].units + &lot.units;
        if units.is_zero() {
            lots.remove(i);
        } else {
            lots[i].units = units;
        }
    } else if !lot.units.is_zero() {
        lots.push(lot);
    }
}

/// `Inventory.average()`'s cost: the lots' total cost over their total
/// units, `None` when the units sum to zero.
fn average_cost(lots: &[Lot]) -> Option<Number> {
    let mut total_units = Number::ZERO;
    let mut total_cost = Number::ZERO;
    for lot in lots {
        total_units += &lot.units;
        total_cost += &lot.units * &lot.cost;
    }
    total_cost.checked_div(total_units)
}

impl RegularPlugin for CheckAverageCostPlugin {}

#[cfg(test)]
mod check_average_cost_tests {
    use super::*;
    use crate::types::*;

    #[test]
    fn average_is_exact_for_a_recurring_cost() {
        let lots = [(1, 10), (2, 20)].map(|(units, cost)| Lot {
            units: Number::from(units),
            cost: Number::from(cost),
            date: None,
            label: None,
        });
        assert_eq!(average_cost(&lots).unwrap().to_string(), "(50 / 3)");
        assert_eq!(average_cost(&[]), None);
    }

    fn open_with_none_booking(account: &str) -> DirectiveWrapper {
        DirectiveWrapper {
            directive_type: "open".to_string(),
            date: "2024-01-01".to_string(),
            filename: None,
            lineno: None,
            data: DirectiveData::Open(OpenData {
                account: account.to_string(),
                currencies: vec![],
                booking: Some("NONE".to_string()),
                metadata: vec![],
            }),
        }
    }

    #[test]
    fn test_check_average_cost_matching() {
        let plugin = CheckAverageCostPlugin::new();

        let input = PluginInput {
            directives: vec![
                open_with_none_booking("Assets:Broker"),
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-01-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Buy".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "10".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "100.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-02-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Sell at avg cost".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "-5".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "100.00".to_string(),
                                }), // Matches average
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
            ],
            options: PluginOptions {
                operating_currencies: vec!["USD".to_string()],
                title: None,
                ..Default::default()
            },
            config: None,
        };

        let output = plugin.process(input);
        assert_eq!(output.errors.len(), 0);
    }

    #[test]
    fn test_check_average_cost_mismatch() {
        let plugin = CheckAverageCostPlugin::new();

        let input = PluginInput {
            directives: vec![
                open_with_none_booking("Assets:Broker"),
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-01-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Buy at 100".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "10".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "100.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-02-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Sell at wrong cost".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "-5".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "90.00".to_string(),
                                }), // 10% different from avg
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
            ],
            options: PluginOptions {
                operating_currencies: vec!["USD".to_string()],
                title: None,
                ..Default::default()
            },
            config: None,
        };

        let output = plugin.process(input);
        assert_eq!(output.errors.len(), 1);
        assert!(output.errors[0].message.contains("average cost"));
    }

    #[test]
    fn test_check_average_cost_multiple_buys() {
        let plugin = CheckAverageCostPlugin::new();

        // Buy 10 at $100, then 10 at $120 -> avg = $110
        let input = PluginInput {
            directives: vec![
                open_with_none_booking("Assets:Broker"),
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-01-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Buy at 100".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "10".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "100.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-01-15".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Buy at 120".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "10".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "120.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-02-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Sell at avg cost".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "-5".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "110.00".to_string(),
                                }), // Matches average
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
            ],
            options: PluginOptions {
                operating_currencies: vec!["USD".to_string()],
                title: None,
                ..Default::default()
            },
            config: None,
        };

        let output = plugin.process(input);
        assert_eq!(output.errors.len(), 0);
    }

    #[test]
    fn test_non_none_booking_is_skipped() {
        // Regression test for issue #907: accounts opened with any booking
        // method other than NONE (including the default, an unspecified
        // booking, or explicit STRICT/FIFO/etc.) must be skipped entirely.
        // The booker is responsible for lot matching in those cases, so
        // re-checking here produces false positives like the reporter's
        // "500 USD vs. avg 566.67 USD" error.
        let plugin = CheckAverageCostPlugin::new();

        let input = PluginInput {
            directives: vec![
                // No booking specified (booking: None). Whatever the effective
                // default is — STRICT unless overridden by `option
                // "booking_method"` or a loader setting — it is NOT `NONE`,
                // so the plugin MUST skip this account.
                DirectiveWrapper {
                    directive_type: "open".to_string(),
                    date: "2024-01-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Open(OpenData {
                        account: "Assets:Broker".to_string(),
                        currencies: vec![],
                        booking: None,
                        metadata: vec![],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-01-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Buy at 100".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "10".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "100.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
                DirectiveWrapper {
                    directive_type: "transaction".to_string(),
                    date: "2024-02-01".to_string(),
                    filename: None,
                    lineno: None,
                    data: DirectiveData::Transaction(TransactionData {
                        flag: "*".to_string(),
                        payee: None,
                        narration: "Sell at way-off cost".to_string(),
                        tags: vec![],
                        links: vec![],
                        metadata: vec![],
                        postings: vec![PostingData {
                            account: "Assets:Broker".to_string(),
                            units: Some(AmountData {
                                number: "-5".to_string(),
                                currency: "AAPL".to_string(),
                            }),
                            cost: Some(CostData {
                                // 50% off the average — would fire for NONE,
                                // but must be silent for STRICT/default.
                                number: Some(rustledger_plugin_types::CostNumberData::PerUnit {
                                    value: "50.00".to_string(),
                                }),
                                currency: Some("USD".to_string()),
                                date: None,
                                label: None,
                                merge: false,
                            }),
                            price: None,
                            flag: None,
                            metadata: vec![],
                            span: None,
                        }],
                    }),
                },
            ],
            options: PluginOptions {
                operating_currencies: vec!["USD".to_string()],
                title: None,
                ..Default::default()
            },
            config: None,
        };

        let output = plugin.process(input);
        assert!(
            output.errors.is_empty(),
            "non-NONE accounts must be skipped; got errors: {:?}",
            output.errors
        );
    }
}
