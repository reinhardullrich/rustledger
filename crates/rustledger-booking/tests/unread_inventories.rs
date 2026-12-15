//! Booking with the unread accounts' inventories skipped
//! (`BookingEngine::with_unread_inventories`) against booking that keeps
//! every one.
//!
//! The loader books this way. Booking must not be able to tell: every
//! transaction's result (booked, refused, with what error and gains, with
//! what `residual_zero`), the booked transaction, and the inventory of every
//! account the skip keeps must come out as with nothing skipped, on ledgers
//! that mix skippable accounts with ones at cost, elided amounts, numbers
//! without a currency, and numbers at the edge of `Decimal`'s range.
//!
//! Debug builds also assert, on every booking, that no skipped account is
//! read and that every skipped `add` would have succeeded; this test drives
//! shapes the corpus does not have, and holds the outputs in release builds.

use proptest::prelude::*;
use rustledger_booking::{BookingEngine, UnreadInventories};
use rustledger_core::dec;
use rustledger_core::{
    Amount, BookingMethod, CostNumber, CostSpec, Directive, IncompleteAmount, Number, Posting,
    PriceAnnotation, Span, Spanned, Transaction,
};

const ACCOUNTS: [&str; 4] = ["Assets:A", "Assets:B", "Assets:C", "Assets:Stock"];
const CURRENCIES: [&str; 3] = ["USD", "EUR", "HOOL"];

fn number() -> impl Strategy<Value = Number> {
    prop_oneof![
        20 => prop::sample::select(vec![
            dec!(0),
            dec!(1),
            dec!(-1),
            dec!(2.50),
            dec!(-0.71),
            dec!(10),
            dec!(-10.000),
        ]),
        9 => (-2000_i64..2000, 0_u32..4).prop_map(|(m, s)| Number::new(m, s)),
        // Exercise the same optimization across the compact decimal boundary.
        1 => prop::sample::select(vec![
            dec!(600000000000000000000000000),
            dec!(-600000000000000000000000000),
            dec!(70000000000000000000000000000),
            Number::MAX,
            Number::MIN,
        ]),
    ]
}

fn account() -> impl Strategy<Value = &'static str> {
    prop::sample::select(ACCOUNTS.to_vec())
}

fn currency() -> impl Strategy<Value = &'static str> {
    prop::sample::select(CURRENCIES.to_vec())
}

fn posting() -> impl Strategy<Value = Posting> {
    prop_oneof![
        // Written, cost-less: what the skip leaves out.
        6 => (account(), number(), currency(), prop::option::of((number(), currency())))
            .prop_map(|(a, n, c, price)| {
                let posting = Posting::new(a, Amount::new(n, c));
                match price {
                    None => posting,
                    Some((p, pc)) => posting.with_price(PriceAnnotation::unit(Amount::new(p, pc))),
                }
            }),
        // At cost, by number or `{}`, on any account: buys and sales.
        2 => (account(), number(), prop::option::of(prop::sample::select(vec![dec!(10), dec!(12.50)])))
            .prop_map(|(a, n, cost)| {
                Posting::new(a, Amount::new(n, "HOOL")).with_cost(CostSpec {
                    number: cost.clone().map(|value| CostNumber::PerUnit { value }),
                    currency: cost.map(|_| "USD".into()),
                    ..CostSpec::default()
                })
            }),
        1 => account().prop_map(Posting::auto),
        1 => (account(), number())
            .prop_map(|(a, n)| Posting::with_incomplete(a, IncompleteAmount::NumberOnly(n))),
        1 => (account(), currency())
            .prop_map(|(a, c)| Posting::with_incomplete(a, IncompleteAmount::CurrencyOnly(c.into()))),
    ]
}

fn transaction() -> impl Strategy<Value = Transaction> {
    prop::collection::vec(posting(), 0..5).prop_map(|postings| {
        let date = rustledger_core::naive_date(2024, 1, 2).expect("valid date");
        postings
            .into_iter()
            .enumerate()
            .fold(Transaction::new(date, "t"), |t, (i, p)| {
                t.with_posting(Spanned::new(p, Span::new(i, i + 1)))
            })
    })
}

/// `account`'s positions and per-currency totals, `Debug` so scale counts.
fn shape(engine: &BookingEngine, account: &str) -> String {
    engine.inventory(&account.into()).map_or_else(
        || "none".to_string(),
        |inv| {
            let units: Vec<String> = CURRENCIES
                .iter()
                .map(|c| format!("{:?}", inv.units(c)))
                .collect();
            format!("{:?} {units:?}", inv.positions().collect::<Vec<_>>())
        },
    )
}

/// Book `txns` on both engines and compare everything booking hands back,
/// and each kept account's inventory after every transaction.
fn compare(txns: &[Transaction], method: BookingMethod, pre_book: bool) {
    let stream: Vec<Directive> = txns.iter().cloned().map(Directive::Transaction).collect();
    let unread = UnreadInventories::of(&stream);
    let kept: Vec<&str> = ACCOUNTS
        .iter()
        .copied()
        .filter(|a| !unread.skips(&(*a).into()))
        .collect();
    let mut skip = BookingEngine::with_method(method).with_unread_inventories(Some(unread));
    let mut keep = BookingEngine::with_method(method);
    for (n, written) in txns.iter().enumerate() {
        let mut a = written.clone();
        let mut b = written.clone();
        let (ra, rb) = if pre_book {
            let pa = skip.pre_booker().pre_book(&mut a);
            let pb = keep.pre_booker().pre_book(&mut b);
            (
                skip.book_interpolate_apply_pre_booked(&mut a, pa),
                keep.book_interpolate_apply_pre_booked(&mut b, pb),
            )
        } else {
            (
                skip.book_interpolate_apply_recorded(&mut a),
                keep.book_interpolate_apply_recorded(&mut b),
            )
        };
        assert_eq!(
            format!("{ra:?}"),
            format!("{rb:?}"),
            "result of transaction {n}: {written:?}"
        );
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "booked transaction {n}");
        for account in &kept {
            assert_eq!(
                shape(&skip, account),
                shape(&keep, account),
                "{account} after transaction {n}: {written:?}"
            );
        }
    }
}

proptest! {
    #![proptest_config(rustledger_proptest::config!(512))]

    #[test]
    fn skipping_unread_inventories_books_as_keeping_them(
        txns in prop::collection::vec(transaction(), 1..12),
        method in prop::sample::select(vec![
            BookingMethod::Fifo,
            BookingMethod::Strict,
            BookingMethod::None,
            BookingMethod::Average,
        ]),
        pre_book in any::<bool>(),
    ) {
        compare(&txns, method, pre_book);
    }
}

fn txn(postings: Vec<Posting>) -> Transaction {
    let date = rustledger_core::naive_date(2024, 1, 2).expect("valid date");
    postings
        .into_iter()
        .enumerate()
        .fold(Transaction::new(date, "t"), |t, (i, p)| {
            t.with_posting(Spanned::new(p, Span::new(i, i + 1)))
        })
}

/// A transfer ledger with nothing at cost: every account skipped, and booking
/// (including an unbalanced transaction's verdict) unchanged.
#[test]
fn test_unread_inventories_transfer_ledger_skips_every_account() {
    let txns: Vec<Transaction> = (0..100_usize)
        .map(|i| {
            let n = Number::new(i64::try_from(i).expect("small") + 1, 2);
            txn(vec![
                Posting::new(ACCOUNTS[i % 3], Amount::new(n.clone(), "USD")),
                Posting::new(
                    ACCOUNTS[(i + 1) % 3],
                    Amount::new(if i == 7 { -n + dec!(0.01) } else { -n }, "USD"),
                ),
            ])
        })
        .collect();
    let stream: Vec<Directive> = txns.iter().cloned().map(Directive::Transaction).collect();
    let unread = UnreadInventories::of(&stream);
    assert!(ACCOUNTS.iter().all(|a| unread.skips(&(*a).into())));
    for pre_book in [false, true] {
        compare(&txns, BookingMethod::Strict, pre_book);
    }
}

/// A lot bought and sold beside cost-less postings to the same account, and
/// a sale whose cash leg is elided: the stock and the elided account are
/// kept, the rest skipped, and the sale books against the lots as before.
#[test]
fn test_unread_inventories_keeps_accounts_at_cost() {
    let cost = |n: Number| {
        Posting::new("Assets:Stock", Amount::new(n, "HOOL")).with_cost(CostSpec {
            number: Some(CostNumber::PerUnit { value: dec!(10) }),
            currency: Some("USD".into()),
            ..CostSpec::default()
        })
    };
    let txns = vec![
        txn(vec![
            cost(dec!(5)),
            Posting::new("Assets:A", Amount::new(dec!(-50), "USD")),
        ]),
        // A cost-less move into the same account: AVERAGE pools it.
        txn(vec![
            Posting::new("Assets:Stock", Amount::new(dec!(1), "HOOL")),
            Posting::new("Assets:B", Amount::new(dec!(-1), "HOOL")),
        ]),
        txn(vec![
            Posting::new("Assets:Stock", Amount::new(dec!(-2), "HOOL"))
                .with_cost(CostSpec::default()),
            Posting::auto("Assets:C"),
        ]),
    ];
    let stream: Vec<Directive> = txns.iter().cloned().map(Directive::Transaction).collect();
    let unread = UnreadInventories::of(&stream);
    assert!(!unread.skips(&"Assets:Stock".into()));
    assert!(!unread.skips(&"Assets:C".into()));
    assert!(unread.skips(&"Assets:A".into()));
    assert!(unread.skips(&"Assets:B".into()));
    for method in [
        BookingMethod::Fifo,
        BookingMethod::Strict,
        BookingMethod::Average,
    ] {
        for pre_book in [false, true] {
            compare(&txns, method, pre_book);
        }
    }
}

#[test]
fn test_unread_inventories_across_promotion() {
    let txns = vec![
        txn(vec![
            Posting::new("Assets:A", Amount::new(Number::MAX, "USD")),
            Posting::new("Assets:B", Amount::new(Number::MIN, "USD")),
        ]),
        txn(vec![
            Posting::new("Assets:A", Amount::new(dec!(1), "USD")),
            Posting::new("Assets:B", Amount::new(dec!(-1), "USD")),
        ]),
    ];
    for pre_book in [false, true] {
        compare(&txns, BookingMethod::Strict, pre_book);
    }
}
