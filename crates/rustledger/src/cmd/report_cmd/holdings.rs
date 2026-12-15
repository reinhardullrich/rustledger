//! Holdings report - Investment holdings with cost basis.

use super::{NumberFormats, OutputFormat, csv_escape, json_escape, push_padded};
use anyhow::Result;
use rustledger_core::DisplayContext;
use rustledger_core::Number;
use std::collections::BTreeMap;
use std::io::Write;

/// Generate a holdings report with cost basis.
pub(super) fn report_holdings<W: Write>(
    balances: &rustledger_booking::Balances,
    account_types: &rustledger_core::AccountTypes,
    account_filter: Option<&str>,
    ctx: &DisplayContext,
    format: &OutputFormat,
    writer: &mut W,
) -> Result<()> {
    // A unit can have lots denominated in several different currencies.
    // None means no cost was supplied.
    let mut holdings = BTreeMap::new();

    // Separate sides only after booking has removed closed lots.
    for (account, inventory) in balances {
        if account_filter.is_some_and(|filter| !account.starts_with(filter))
            || account_types.kind(account) != Some(rustledger_core::AccountTypeKind::Assets)
        {
            continue;
        }
        for position in inventory.positions().filter(|p| !p.is_empty()) {
            let units = &position.units;
            let key = (
                account,
                &units.currency,
                position.cost.as_ref().map(|cost| &cost.currency),
                units.number.is_sign_negative(),
            );
            let entry = holdings.entry(key).or_insert((Number::ZERO, Number::ZERO));
            entry.0 += &units.number;
            if let Some(cost) = &position.cost {
                entry.1 += cost.total_cost(units.number.clone()).number;
            }
        }
    }

    // Collect rows: (account, units, currency, cost basis, cost currency).
    // Units and cost basis render through the ledger's DisplayContext so
    // precision follows ledger convention, not booking-arithmetic scale (U4).
    // Units keep the places they have, up to the most the ledger wrote for
    // the commodity (`format_units_number`): 25.5 VTI in a ledger of whole
    // VTI is `25.5`, not `26` (#3359). The cost basis is money, at the
    // display precision.
    let mut formats = NumberFormats::new(ctx);
    let mut rows: Vec<(String, String, String, String, String)> = Vec::new();
    for ((account, currency, basis_currency, _), (units, basis)) in &holdings {
        let mut units_shown = String::new();
        let mut cost_basis_shown = String::new();
        if matches!(format, OutputFormat::Json | OutputFormat::Csv) {
            units_shown = format.amount(ctx, units, currency);
            if let Some(ccy) = basis_currency {
                cost_basis_shown = format.amount(ctx, basis, ccy);
            }
        } else {
            formats.push_units(units.clone(), currency.as_str(), &mut units_shown);
            if let Some(ccy) = basis_currency {
                formats.push(basis.clone(), ccy.as_str(), &mut cost_basis_shown);
            }
        }
        rows.push((
            account.to_string(),
            units_shown,
            currency.to_string(),
            cost_basis_shown,
            basis_currency
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
        ));
    }

    match format {
        OutputFormat::Csv => {
            writeln!(writer, "account,units,currency,cost_basis,cost_currency")?;
            for (account, units, currency, cost_basis, cost_currency) in &rows {
                // `csv_escape` on the numeric fields: with `render_commas`
                // they contain thousands separators (review catch).
                writeln!(
                    writer,
                    "{},{},{},{},{}",
                    csv_escape(account),
                    csv_escape(units),
                    currency,
                    csv_escape(cost_basis),
                    cost_currency
                )?;
            }
        }
        OutputFormat::Json => {
            writeln!(writer, "[")?;
            for (i, (account, units, currency, cost_basis, cost_currency)) in
                rows.iter().enumerate()
            {
                let comma = if i < rows.len() - 1 { "," } else { "" };
                writeln!(
                    writer,
                    r#"  {{"account": "{}", "units": "{}", "currency": "{}", "cost_basis": "{}", "cost_currency": "{}"}}{}"#,
                    json_escape(account),
                    units,
                    currency,
                    cost_basis,
                    cost_currency,
                    comma
                )?;
            }
            writeln!(writer, "]")?;
        }
        OutputFormat::Text => {
            writeln!(writer, "Holdings")?;
            writeln!(writer, "{}", "=".repeat(80))?;
            writeln!(writer)?;
            writeln!(
                writer,
                "{:50} {:>12} {:>6} {:>12} {:>6}",
                "Account", "Units", "Curr", "Cost Basis", "Curr"
            )?;
            writeln!(writer, "{}", "-".repeat(80))?;

            // `{account:50} {units:>12} {currency:>6} {cost_basis:>12}
            // {cost_currency:>6}`, laid out by hand into one reused line:
            // `fmt` pads one `char` at a time.
            let mut line = String::new();
            for (account, units, currency, cost_basis, cost_currency) in &rows {
                line.clear();
                push_padded(&mut line, account, 50, false);
                line.push(' ');
                push_padded(&mut line, units, 12, true);
                line.push(' ');
                push_padded(&mut line, currency, 6, true);
                line.push(' ');
                push_padded(&mut line, cost_basis, 12, true);
                line.push(' ');
                push_padded(&mut line, cost_currency, 6, true);
                line.push('\n');
                writer.write_all(line.as_bytes())?;
            }
        }
    }

    Ok(())
}
