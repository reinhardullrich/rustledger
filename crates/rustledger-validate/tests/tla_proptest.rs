//! Property-Based Tests from TLA+ Invariants for Validation
//!
//! These tests use proptest to verify that the validation implementation
//! satisfies the same invariants defined in ValidationCorrect.tla.
//!
//! Reference: spec/tla/ValidationCorrect.tla

use proptest::prelude::*;
use rustledger_core::NaiveDate;
use rustledger_core::Number;
use rustledger_core::Spanned;
use rustledger_core::{Amount, Balance, Directive, IncompleteAmount, Open, Posting, Transaction};
use rustledger_validate::ErrorCode;

mod common;
use common::validate;

// ============================================================================
// Test Strategies
// ============================================================================

fn date_strategy() -> impl Strategy<Value = NaiveDate> {
    (2020i32..2025, 1u32..13, 1u32..29).prop_map(|(y, m, d)| {
        rustledger_core::naive_date(y, m, d)
            .unwrap_or(rustledger_core::naive_date(y, m, 1).unwrap())
    })
}

fn account_strategy() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "Assets:Bank:Checking".to_string(),
        "Assets:Bank:Savings".to_string(),
        "Expenses:Food".to_string(),
        "Income:Salary".to_string(),
        "Liabilities:CreditCard".to_string(),
    ])
}

/// Helper to create a complete amount for postings
fn complete(number: Number, currency: &str) -> Option<IncompleteAmount> {
    Some(IncompleteAmount::Complete(Amount::new(number, currency)))
}

// ============================================================================
// Validation Tests (from ValidationCorrect.tla)
// ============================================================================

proptest! {
    #![proptest_config(rustledger_proptest::config!(50))]

    /// TLA+ ValidationCorrect ErrorMeansFirstMismatch:
    /// If a balance assertion error is reported, the expected and actual differ
    #[test]
    fn prop_balance_error_means_mismatch(
        open_date in date_strategy(),
        balance_date in date_strategy(),
        actual_balance in 0i64..1000,
        wrong_expected in 0i64..1000,
    ) {
        // Ensure balance_date is after open_date
        let balance_date = if balance_date <= open_date {
            open_date .checked_add(jiff::ToSpan::days(1)).unwrap()
        } else {
            balance_date
        };

        prop_assume!(actual_balance != wrong_expected);

        let account = "Assets:Bank:Checking".to_string();

        // Create directives: open account, add balance, check wrong balance
        let directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            // Transaction to set actual balance
            Directive::Transaction(Transaction {
                date: open_date,
                flag: '*',
                payee: None,
                narration: "Initial deposit".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.clone().into(),
                        units: complete(Number::from(actual_balance), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: complete(Number::from(-actual_balance), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
            // Balance assertion with wrong expected
            Directive::Balance(Balance::new(balance_date, account, Amount::new(Number::from(wrong_expected), "USD"))),
        ];

        let errors = validate(&directives);

        // Should have balance error
        let has_balance_error = errors.iter().any(|e| e.code == ErrorCode::BalanceAssertionFailed);

        prop_assert!(
            has_balance_error,
            "Balance assertion should fail when expected ({}) != actual ({})",
            wrong_expected, actual_balance
        );
    }

    /// TLA+ ValidationCorrect ErrorDetailsConsistent:
    /// No error when balance assertion matches actual balance
    #[test]
    fn prop_no_error_when_balance_matches(
        open_date in date_strategy(),
        balance_date in date_strategy(),
        balance_amount in 1i64..1000,
    ) {
        // Ensure balance_date is after open_date
        let balance_date = if balance_date <= open_date {
            open_date .checked_add(jiff::ToSpan::days(1)).unwrap()
        } else {
            balance_date
        };

        let account = "Assets:Bank:Checking".to_string();

        // Create directives: open account, add balance, check correct balance
        let directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            // Transaction to set balance
            Directive::Transaction(Transaction {
                date: open_date,
                flag: '*',
                payee: None,
                narration: "Initial deposit".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.clone().into(),
                        units: complete(Number::from(balance_amount), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: complete(Number::from(-balance_amount), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
            // Balance assertion with correct expected
            Directive::Balance(Balance::new(balance_date, account, Amount::new(Number::from(balance_amount), "USD"))),
        ];

        let errors = validate(&directives);

        // Should NOT have balance assertion failed error
        let has_balance_error = errors.iter().any(|e| e.code == ErrorCode::BalanceAssertionFailed);

        prop_assert!(
            !has_balance_error,
            "No balance error when expected ({}) == actual",
            balance_amount
        );
    }

    /// TLA+ ValidationCorrect NonNegativeBalance:
    /// Balance tracking is accurate across multiple transactions
    #[test]
    fn prop_balance_tracking_accurate(
        open_date in date_strategy(),
        deposits in prop::collection::vec(1i64..100, 1..5),
    ) {
        let account = "Assets:Bank:Checking".to_string();
        let mut directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
        ];

        let mut total = 0i64;
        for (i, deposit) in deposits.iter().enumerate() {
            total += deposit;
            let txn_date = open_date .checked_add(jiff::ToSpan::days(i as i64 + 1)).unwrap();

            directives.push(Directive::Transaction(Transaction {
                date: txn_date,
                flag: '*',
                payee: None,
                narration: format!("Deposit {}", i + 1).into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.clone().into(),
                        units: complete(Number::from(*deposit), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Income:Salary".into(),
                        units: complete(Number::from(-*deposit), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }));
        }

        // Add balance assertion at end
        let balance_date = open_date.checked_add(jiff::ToSpan::days(deposits.len() as i64 + 2)).unwrap();
        directives.push(Directive::Balance(Balance::new(balance_date, account, Amount::new(Number::from(total), "USD"))));

        let errors = validate(&directives);

        // Should NOT have balance assertion failed error
        let has_balance_error = errors.iter().any(|e| e.code == ErrorCode::BalanceAssertionFailed);

        prop_assert!(
            !has_balance_error,
            "Balance should be {} after {} deposits, errors: {:?}",
            total, deposits.len(), errors
        );
    }
}

// ============================================================================
// Account Lifecycle Tests (from AccountStateMachine.tla)
// ============================================================================

proptest! {
    #![proptest_config(rustledger_proptest::config!(50))]

    /// Account must be opened before use
    #[test]
    fn prop_account_must_be_opened(
        date in date_strategy(),
        account in account_strategy(),
    ) {
        // Transaction without opening the account first
        let directives = vec![
            Directive::Transaction(Transaction {
                date,
                flag: '*',
                payee: None,
                narration: "Test transaction".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.clone().into(),
                        units: complete(Number::from(100), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: complete(Number::from(-100), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
        ];

        let errors = validate(&directives);

        // Should have account not open error
        let has_not_open_error = errors.iter().any(|e| e.code == ErrorCode::AccountNotOpen);

        prop_assert!(
            has_not_open_error,
            "Should report error when using unopened account: {}",
            account
        );
    }

    /// Duplicate account opens are detected
    #[test]
    fn prop_no_duplicate_opens(
        date1 in date_strategy(),
        date2 in date_strategy(),
        account in account_strategy(),
    ) {
        // Open account twice
        let directives = vec![
            Directive::Open(Open {
                date: date1,
                account: account.clone().into(),
                currencies: vec![],
                booking: None,
                meta: Default::default(),
            }),
            Directive::Open(Open {
                date: date2,
                account: account.clone().into(),
                currencies: vec![],
                booking: None,
                meta: Default::default(),
            }),
        ];

        let errors = validate(&directives);

        // Should have duplicate open error
        let has_duplicate_error = errors.iter().any(|e| e.code == ErrorCode::AccountAlreadyOpen);

        prop_assert!(
            has_duplicate_error,
            "Should detect duplicate open for account: {}",
            account
        );
    }
}

// ============================================================================
// Additional Validation Invariants (from ValidationCorrect.tla)
// ============================================================================

proptest! {
    #![proptest_config(rustledger_proptest::config!(50))]

    /// TLA+ ValidationCorrect: Validation is deterministic.
    ///
    /// Running validate() twice on the same directives should produce
    /// identical error sets.
    #[test]
    fn prop_validation_deterministic(
        open_date in date_strategy(),
        balance_amount in 1i64..1000,
    ) {
        let account = "Assets:Bank:Checking".to_string();

        let directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            Directive::Transaction(Transaction {
                date: open_date,
                flag: '*',
                payee: None,
                narration: "Initial deposit".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.into(),
                        units: complete(Number::from(balance_amount), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: complete(Number::from(-balance_amount), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
        ];

        let errors1 = validate(&directives);
        let errors2 = validate(&directives);

        // Same number of errors
        prop_assert_eq!(
            errors1.len(),
            errors2.len(),
            "Validation should be deterministic"
        );

        // Same error codes
        for (e1, e2) in errors1.iter().zip(errors2.iter()) {
            prop_assert_eq!(
                e1.code,
                e2.code,
                "Error codes should match"
            );
        }
    }

    /// A balance assertion succeeds exactly when the two amounts are equal.
    #[test]
    fn prop_balance_requires_equality_at_every_scale(
        open_date in date_strategy(),
        actual_balance in 100i64..1000,
    ) {
        let balance_date = open_date .checked_add(jiff::ToSpan::days(1)).unwrap();
        let account = "Assets:Bank:Checking".to_string();

        let actual_dec = Number::new(actual_balance, 2);
        let mut directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            Directive::Transaction(Transaction {
                date: open_date,
                flag: '*',
                payee: None,
                narration: "Initial deposit".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account.clone().into(),
                        units: Some(IncompleteAmount::Complete(Amount::new(actual_dec.clone(), "USD"))),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: Some(IncompleteAmount::Complete(Amount::new(-actual_dec.clone(), "USD"))),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
        ];
        let tiny = Number::ONE / Number::from(3) / Number::from(1000000000);
        for diff in [Number::ZERO, Number::new(1,3), Number::new(-2,2), tiny.clone(), -tiny] {
            let expected = actual_dec.clone() + diff.clone();
            directives.push(Directive::Balance(Balance::new(balance_date,account.clone(),Amount::new(expected.clone(),"USD"))));
            let errors=validate(&directives);
            let mismatch=errors.iter().any(|e| e.code == ErrorCode::BalanceAssertionFailed);
            prop_assert_eq!(mismatch,!diff.is_zero(),"actual={}, expected={}",actual_dec,expected);
            directives.pop();
        }
    }

    /// TLA+ ValidationCorrect: First error detected is accurate.
    ///
    /// Multiple balance assertion failures should all be reported with
    /// accurate expected vs actual values.
    #[test]
    fn prop_multiple_balance_errors_reported(
        open_date in date_strategy(),
        actual_balance in 100i64..500,
    ) {
        let account1 = "Assets:Bank:Checking".to_string();
        let account2 = "Assets:Bank:Savings".to_string();
        let balance_date = open_date .checked_add(jiff::ToSpan::days(1)).unwrap();

        let wrong_expected1 = actual_balance + 100;
        let wrong_expected2 = actual_balance + 200;

        let directives = vec![
            Directive::Open(Open {
                date: open_date,
                account: account1.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            Directive::Open(Open {
                date: open_date,
                account: account2.clone().into(),
                currencies: vec!["USD".into()],
                booking: None,
                meta: Default::default(),
            }),
            Directive::Transaction(Transaction {
                date: open_date,
                flag: '*',
                payee: None,
                narration: "Initial deposits".into(),
                extras: rustledger_core::TransactionExtras::new(),
                postings: vec![
                    Spanned::synthesized(Posting {
                        account: account1.clone().into(),
                        units: complete(Number::from(actual_balance), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: account2.clone().into(),
                        units: complete(Number::from(actual_balance), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                    Spanned::synthesized(Posting {
                        account: "Equity:Opening".into(),
                        units: complete(Number::from(-actual_balance * 2), "USD"),
                        cost: None,
                        price: None,
                        flag: None,
                        meta: Default::default(),
                        comments: rustledger_core::PostingComments::new(),
                        booking: Default::default(),
                    }),
                ],
                meta: Default::default(),
            }),
            Directive::Balance(Balance::new(balance_date, account1, Amount::new(Number::from(wrong_expected1), "USD"))),
            Directive::Balance(Balance::new(balance_date, account2, Amount::new(Number::from(wrong_expected2), "USD"))),
        ];

        let errors = validate(&directives);

        // Should have two balance assertion errors
        let balance_error_count = errors
            .iter()
            .filter(|e| e.code == ErrorCode::BalanceAssertionFailed)
            .count();

        prop_assert_eq!(
            balance_error_count,
            2,
            "Should report two balance assertion errors, got: {:?}",
            errors
        );
    }
}
