//! Source transfer instructions and report projections use the same event identities.
use rustledger_core::{Directive, Moment, Settlement, Transfer};
use rustledger_loader::{LoadOptions, Loader, VirtualFileSystem, process_for_report};

#[test]
fn report_projection_preserves_the_original_moments() {
    let source = r#"option "display_precision" "BTC:0.00000001"
2026-01-01 open Assets:ExchangeA BTC "FIFO"
2026-01-01 open Assets:ExchangeB BTC "FIFO"
2026-01-01 open Assets:Cash EUR

2026-12-30T09:00:00.123456789Z * "Buy"
  event_id: "trade-a"
  execution_sequence: 42
  execution_id: "1093"
  Assets:ExchangeA  1 BTC {100 EUR}
  Assets:Cash

2026-12-31T21:30:00Z * "Move"
  transfer_id: "move-7"
  received: "2026-12-31T22:30:00Z"
  Assets:ExchangeA  -1 BTC
  Assets:ExchangeB   1 BTC

2027-01-01T00:15:00+02:00 price BTC 105 EUR
"#;
    let mut fs = VirtualFileSystem::new();
    fs.add_file("/move.bean", source.to_string());
    let raw = Loader::new()
        .with_filesystem(Box::new(fs))
        .load("/move.bean".as_ref())
        .unwrap();
    let key = raw
        .directives
        .iter()
        .find_map(|d| match &d.value {
            Directive::Transaction(tx) => tx.execution(),
            _ => None,
        })
        .unwrap();
    assert_eq!(key.event_id(), Some("trade-a"));
    assert_eq!(key.sequence(), Some("42"));
    assert_eq!(key.execution_id(), Some("1093"));
    assert_eq!(
        key.moment().unwrap().to_string(),
        "2026-12-30T09:00:00.123456789Z"
    );
    let types = raw.options.to_account_types();
    let transfers: Vec<_> = raw
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(tx) => Transfer::read(tx, &types).unwrap(),
            _ => None,
        })
        .collect();
    assert_eq!(transfers.len(), 1);
    let transfer = &transfers[0];
    assert_eq!(transfer.principal.number, rustledger_core::Number::ONE);
    let Settlement::Received(received) = transfer.settlement else {
        panic!("expected one receipt")
    };
    let zone = jiff::tz::TimeZone::get("Asia/Nicosia").unwrap();
    let ledger = process_for_report(raw, &LoadOptions::default(), Some(&zone)).unwrap();
    assert!(ledger.errors.is_empty(), "{:?}", ledger.errors);
    let mut moments = Vec::new();
    for d in &ledger.directives {
        let moment = d.value.moment().unwrap();
        if let Moment::Instant(_) = moment {
            assert_eq!(d.value.date(), moment.date_in(&zone));
            moments.push(moment);
        }
    }
    assert_eq!(moments.len(), 4);
    assert_eq!(moments[1], transfer.departure);
    assert_eq!(
        moments[2],
        "2026-12-31T22:15:00Z".parse::<Moment>().unwrap()
    );
    assert_eq!(moments[3], received);
}
