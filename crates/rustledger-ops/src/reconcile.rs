//! Balance reconciliation.
//!
//! Compares imported transactions against a known statement ending balance
//! to check the closing total. Offsetting omissions cannot be detected. Generates
//! balance assertion directives for the ledger.

use bigdecimal::BigDecimal;
use rust_decimal::Decimal;
use rustledger_core::to_bigdecimal;
use rustledger_core::{Amount, Balance, Directive, MetaValue, Metadata, NaiveDate, Transaction};

/// A balance point extracted from a bank statement.
#[derive(Debug, Clone)]
pub struct StatementBalance {
    /// Inclusive closing date of the statement.
    pub date: NaiveDate,
    /// Account this balance applies to.
    pub account: String,
    /// The balance amount.
    pub number: Decimal,
    /// Currency.
    pub currency: String,
}

/// Result of reconciling transactions against a statement balance.
#[derive(Debug)]
pub struct ReconciliationResult {
    /// Whether the computed balance matches the statement balance.
    pub matches: bool,
    /// The expected balance (from the statement).
    pub expected: Decimal,
    /// The computed balance (sum of all transaction postings for the account).
    pub computed: Decimal,
    /// The difference (expected - computed).
    pub difference: Decimal,
    /// A balance assertion directive to add to the ledger.
    pub balance_directive: Directive,
}

/// Reconcile imported transactions against a statement ending balance.
///
/// Computes the sum of all postings to the specified account and compares
/// against the expected ending balance. Returns the result including a
/// balance assertion directive that can be appended to the ledger.
///
/// `opening_balance` is the account balance before the imported transactions
/// (if known). With no opening, report the movement but never certify a match.
/// Callers select the opening boundary. Later transactions are excluded.
///
/// # Errors
/// Returns an error if an amount or the next assertion date cannot be represented.
pub fn reconcile(
    directives: &[Directive],
    ending_balance: &StatementBalance,
    opening_balance: Option<Decimal>,
) -> Result<ReconciliationResult, &'static str> {
    let total = to_bigdecimal(opening_balance.unwrap_or_default())
        + account_total(
            directives,
            &ending_balance.account,
            &ending_balance.currency,
            |date| date <= ending_balance.date,
            false,
        );
    let total =
        rustledger_core::decimal_from_big_exact(&total).ok_or("statement total out of range")?;
    let difference = rustledger_core::checked_sub_exact(ending_balance.number, total)
        .ok_or("statement difference out of range")?;
    let matches = opening_balance.is_some() && difference.is_zero();
    let balance_directive = create_balance_directive(ending_balance)?;

    Ok(ReconciliationResult {
        matches,
        expected: ending_balance.number,
        computed: total,
        difference,
        balance_directive,
    })
}

/// Accumulate before narrowing. A very large movement and its reversal
/// must leave every small posting between them intact.
fn account_total<'a>(
    directives: impl IntoIterator<Item = &'a Directive>,
    account: &str,
    currency: &str,
    include: impl Fn(NaiveDate) -> bool,
    descendants: bool,
) -> BigDecimal {
    directives
        .into_iter()
        .filter_map(|d| match d {
            Directive::Transaction(txn) if include(txn.date) => {
                Some(transaction_total(txn, account, currency, descendants))
            }
            _ => None,
        })
        .sum()
}

fn transaction_total(
    txn: &Transaction,
    account: &str,
    currency: &str,
    descendants: bool,
) -> BigDecimal {
    txn.postings
        .iter()
        .filter(|p| {
            if descendants {
                rustledger_core::is_subaccount_or_equal(p.account.as_str(), account)
            } else {
                p.account.as_str() == account
            }
        })
        .filter_map(|p| p.amount())
        .filter(|u| u.currency.as_str() == currency)
        .map(|u| to_bigdecimal(u.number))
        .sum()
}

/// A statement's account and all its sub-accounts, as for a balance assertion.
pub(crate) fn account_tree_total<'a>(
    directives: impl IntoIterator<Item = &'a Directive>,
    account: &str,
    currency: &str,
    include: impl Fn(NaiveDate) -> bool,
) -> BigDecimal {
    account_total(directives, account, currency, include, true)
}

/// The movement of a statement account including its sub-accounts.
pub(crate) fn transaction_tree_total(
    txn: &Transaction,
    account: &str,
    currency: &str,
) -> BigDecimal {
    transaction_total(txn, account, currency, true)
}

/// Create a core balance-assertion [`Directive`] from a statement balance.
///
/// Assertions run before the day's transactions. Test the close on the
/// next morning with zero tolerance.
///
/// # Errors
/// Returns an error when the closing date has no representable successor.
pub fn create_balance_directive(balance: &StatementBalance) -> Result<Directive, &'static str> {
    let date = balance
        .date
        .tomorrow()
        .map_err(|_| "statement date has no next day")?;
    let amount = Amount::new(balance.number, balance.currency.as_str());
    let mut meta = Metadata::default();
    meta.insert("import-reconcile".to_string(), MetaValue::Bool(true));
    Ok(Directive::Balance(
        Balance::new(date, balance.account.as_str(), amount)
            .with_tolerance(Decimal::ZERO)
            .with_meta(meta),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustledger_core::Posting;

    fn make_txn(date: &str, account: &str, amount: &str, currency: &str) -> Directive {
        let txn = Transaction::new(date.parse::<NaiveDate>().unwrap(), "Test")
            .with_synthesized_posting(Posting::new(
                account,
                Amount::new(amount.parse::<Decimal>().unwrap(), currency),
            ))
            .with_synthesized_posting(Posting::auto("Expenses:Unknown"));
        Directive::Transaction(txn)
    }

    #[test]
    fn reconcile_matches() {
        let directives = vec![
            make_txn("2024-01-15", "Assets:Checking", "-50.00", "USD"),
            make_txn("2024-01-16", "Assets:Checking", "-30.00", "USD"),
            make_txn("2024-01-17", "Assets:Checking", "100.00", "USD"),
        ];
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(102_000, 2), // 1020.00 (opening 1000 + 20 net)
            currency: "USD".to_string(),
        };
        let result = reconcile(&directives, &balance, Some(Decimal::new(100_000, 2))).unwrap();
        assert!(result.matches);
        assert_eq!(result.difference, Decimal::ZERO);
    }

    #[test]
    fn reconcile_mismatch() {
        let directives = vec![make_txn("2024-01-15", "Assets:Checking", "-50.00", "USD")];
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(100_000, 2), // 1000.00
            currency: "USD".to_string(),
        };
        // Opening 1000, spent 50, should be 950 but statement says 1000
        let result = reconcile(&directives, &balance, Some(Decimal::new(100_000, 2))).unwrap();
        assert!(!result.matches);
        assert_eq!(result.difference, Decimal::new(5000, 2)); // 50.00
    }

    #[test]
    fn reconcile_no_opening_balance() {
        let directives = vec![
            make_txn("2024-01-15", "Assets:Checking", "-50.00", "USD"),
            make_txn("2024-01-16", "Assets:Checking", "100.00", "USD"),
        ];
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(5000, 2), // 50.00
            currency: "USD".to_string(),
        };
        let result = reconcile(&directives, &balance, None).unwrap();
        assert!(!result.matches);
        assert!(result.difference.is_zero());
    }

    #[test]
    fn reconcile_ignores_other_accounts() {
        let directives = vec![
            make_txn("2024-01-15", "Assets:Checking", "-50.00", "USD"),
            make_txn("2024-01-15", "Assets:Savings", "50.00", "USD"),
        ];
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(-5000, 2), // -50.00
            currency: "USD".to_string(),
        };
        let result = reconcile(&directives, &balance, Some(Decimal::ZERO)).unwrap();
        assert!(result.matches);
    }

    #[test]
    fn exact_cutoff_and_dust() {
        let mut close = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:A".into(),
            number: Decimal::new(9, 3),
            currency: "BTC".into(),
        };
        let rows = [make_txn("2024-02-01", "Assets:A", "0.009", "BTC")];
        assert!(
            !reconcile(&rows, &close, Some(Decimal::ZERO))
                .unwrap()
                .matches
        );
        close.date = "2024-02-01".parse().unwrap();
        assert!(
            reconcile(&rows, &close, Some(Decimal::ZERO))
                .unwrap()
                .matches
        );
        close.date = NaiveDate::MAX;
        assert!(create_balance_directive(&close).is_err());
    }

    #[test]
    fn balance_directive_created() {
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(100_000, 2),
            currency: "USD".to_string(),
        };
        let directive = create_balance_directive(&balance).unwrap();
        if let Directive::Balance(b) = &directive {
            assert_eq!(b.tolerance(), Some(Decimal::ZERO));
            assert_eq!(b.date, "2024-02-01".parse::<NaiveDate>().unwrap());
            assert_eq!(b.account.as_str(), "Assets:Checking");
            assert_eq!(b.amount.number, Decimal::new(100_000, 2));
            assert_eq!(b.amount.currency.as_str(), "USD");
        } else {
            panic!("Expected Balance directive");
        }
    }

    #[test]
    fn balance_directive_has_metadata() {
        let balance = StatementBalance {
            date: "2024-01-31".parse().unwrap(),
            account: "Assets:Checking".to_string(),
            number: Decimal::new(100_000, 2),
            currency: "USD".to_string(),
        };
        let directive = create_balance_directive(&balance).unwrap();
        if let Directive::Balance(b) = &directive {
            assert!(b.meta.contains_key("import-reconcile"));
        } else {
            panic!("Expected Balance directive");
        }
    }

    #[test]
    fn test_transaction_tree_total_counts_sub_accounts_only() {
        let txn = Transaction::new("2024-01-15".parse::<NaiveDate>().unwrap(), "Test")
            .with_synthesized_posting(Posting::new(
                "Assets:Broker",
                Amount::new(Decimal::new(-40, 0), "USD"),
            ))
            .with_synthesized_posting(Posting::new(
                "Assets:Broker:Cash",
                Amount::new(Decimal::new(100, 0), "USD"),
            ))
            .with_synthesized_posting(Posting::new(
                "Assets:BrokerOther",
                Amount::new(Decimal::new(7, 0), "USD"),
            ));
        assert_eq!(
            transaction_tree_total(&txn, "Assets:Broker", "USD"),
            to_bigdecimal(Decimal::new(60, 0))
        );
        assert_eq!(
            transaction_total(&txn, "Assets:Broker", "USD", false),
            to_bigdecimal(Decimal::new(-40, 0))
        );
        assert_eq!(
            transaction_tree_total(&txn, "Assets:Broker", "EUR"),
            to_bigdecimal(Decimal::ZERO)
        );
    }
}
