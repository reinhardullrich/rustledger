//! Period selection and presentation for the shared performance engine.
use super::{
    Diagnostic, Diagnostics, OutputFormat, csv_escape,
    returns::{ReturnsOutcome, fmt_rate},
    sanitize_display,
};
use anyhow::{Context, Result, bail};
use rustledger_core::{Directive, DisplayContext, NaiveDate as Date, Number};
use rustledger_query::performance::{History, Performance, Request, Treatment};
use std::io::Write;

/// Optional arguments for daily performance reporting.
#[derive(Debug, Default, PartialEq, Eq, clap::Args)]
pub struct PeriodOptions {
    /// First included reporting day (YYYY-MM-DD).
    #[arg(long, conflicts_with = "period")]
    pub start: Option<String>,
    /// ytd, qtd, mtd, 365d, a calendar year (YYYY), or inception.
    #[arg(long)]
    pub period: Option<String>,
    /// Restrict investment holdings to this commodity (repeatable).
    #[arg(long)]
    pub security: Vec<String>,
    /// Allow an additional cash denomination for FX attribution and conversion (repeatable).
    #[arg(long)]
    pub cash: Vec<String>,
    /// Associated dividend account prefix (repeatable).
    #[arg(long)]
    pub dividend: Vec<String>,
    /// Realized gain and loss account prefix (repeatable).
    #[arg(long)]
    pub gain: Vec<String>,
    /// Associated interest account prefix (repeatable).
    #[arg(long)]
    pub interest: Vec<String>,
    /// Associated fee account prefix (repeatable).
    #[arg(long)]
    pub fee: Vec<String>,
    /// Associated tax account prefix (repeatable).
    #[arg(long)]
    pub tax: Vec<String>,
    /// net (default), pre-tax or gross.
    #[arg(long)]
    pub treatment: Option<String>,
    /// Refuse prices older than this many calendar days.
    #[arg(long)]
    pub max_age_days: Option<u32>,
}

impl PeriodOptions {
    pub(super) fn is_set(&self) -> bool {
        self != &Self::default()
    }

    fn dates(&self, end_arg: Option<&str>, today: Date) -> Result<(Date, Date)> {
        let end = end_arg
            .map(super::window::parse_ymd)
            .transpose()?
            .unwrap_or(today);
        let start = match (self.start.as_deref(), self.period.as_deref()) {
            (Some(start), None) => super::window::parse_ymd(start)?,
            (None, Some("ytd")) => end.first_of_year(),
            (None, Some("mtd")) => end.first_of_month(),
            (None, Some("qtd")) => Date::new(end.year(), 1 + 3 * ((end.month() - 1) / 3), 1)?,
            // Resolve inception after applying all account and commodity rules.
            (None, Some("inception")) => end,
            (None, Some(period)) if period.ends_with('d') => {
                let days = period
                    .trim_end_matches('d')
                    .parse::<i32>()
                    .context("expected a day count like 365d")?;
                if days <= 0 || period.ends_with("dd") {
                    bail!("expected a positive day count like 365d")
                }
                end.checked_sub(jiff::Span::new().try_days(days - 1)?)?
            }
            (None, Some(year)) if year.len() == 4 && year.bytes().all(|c| c.is_ascii_digit()) => {
                if end_arg.is_some() {
                    bail!("a calendar year already specifies its end")
                }
                let year = year.parse()?;
                return Ok((Date::new(year, 1, 1)?, Date::new(year, 12, 31)?));
            }
            _ => bail!(
                "specify --start YYYY-MM-DD or --period ytd, qtd, mtd, 365d, YYYY or inception"
            ),
        };
        Ok((start, end))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn report(
    directives: &[Directive],
    validation_warnings: &std::collections::BTreeSet<String>,
    operating: &[String],
    investments: &[String],
    income: &[String],
    currency: Option<&str>,
    end: Option<&str>,
    today: Date,
    by_group: bool,
    opts: &PeriodOptions,
    ctx: &DisplayContext,
    format: &OutputFormat,
    writer: &mut impl Write,
    warnings: &mut dyn Diagnostics,
) -> Result<ReturnsOutcome> {
    let utc = jiff::tz::TimeZone::UTC;
    let zone = ctx.reporting_zone.as_ref().unwrap_or(&utc);
    let timezone = zone.iana_name().unwrap_or("UTC");
    let history =
        History::new(directives, timezone, validation_warnings).map_err(anyhow::Error::msg)?;
    let (start, end) = opts.dates(end, today)?;
    let treatment = match opts.treatment.as_deref().unwrap_or("net") {
        "net" => Treatment::Net,
        "gross" => Treatment::Gross,
        "pre-tax" => Treatment::PreTax,
        _ => bail!("expected --treatment net, pre-tax or gross"),
    };
    let mut req = Request {
        grouped: by_group,
        group: None,
        start,
        end,
        timezone: timezone.into(),
        currency: currency.unwrap_or_default().into(),
        investments: investments.to_vec(),
        income: income.to_vec(),
        dividends: opts.dividend.clone(),
        gains: opts.gain.clone(),
        interest: opts.interest.clone(),
        fees: opts.fee.clone(),
        taxes: opts.tax.clone(),
        securities: opts.security.clone(),
        cash: opts.cash.clone(),
        treatment,
        max_age_days: opts.max_age_days,
    };
    req.resolve_currency(operating)
        .map_err(anyhow::Error::msg)?;
    if opts.period.as_deref() == Some("inception") {
        req.start = history.inception(&req).map_err(anyhow::Error::msg)?;
    }
    let start = req.start;
    let scope = req.scope().map_err(anyhow::Error::msg)?;
    let mut groups = Vec::new();
    if by_group {
        for (name, _) in
            rustledger_query::performance::tagged_groups(directives, &scope, end, &mut |_| {})
        {
            groups.push((
                name.clone(),
                Request {
                    group: Some(name),
                    ..req.clone()
                },
            ));
        }
    }
    let mut requests = vec![("TOTAL".to_string(), req)];
    requests.extend(groups);
    let total = requests.len();
    let mut unvaluable = 0;
    let mut json = Vec::new();
    if matches!(format, OutputFormat::Csv) {
        writeln!(writer, "group,start,end,currency,metric,value")?;
    }
    for (name, request) in requests {
        let label = sanitize_display(&name);
        let measured = history.calculate(&request);
        let result = match measured {
            Ok(r) => r,
            Err(e) if by_group && total > 1 => {
                warnings.emit(Diagnostic::message(format!("{label}: {e}")));
                unvaluable += 1;
                match format {
                    OutputFormat::Json => json.push(serde_json::json!({"group":name,"error":e})),
                    OutputFormat::Text => writeln!(writer, "{label} unavailable: {e}")?,
                    OutputFormat::Csv => writeln!(
                        writer,
                        "{},{start},{end},{},error,{}",
                        csv_escape(&label),
                        csv_escape(&request.currency),
                        csv_escape(&e)
                    )?,
                }
                continue;
            }
            Err(e) => bail!("{e}"),
        };
        // The loader already emitted the structured diagnostics once.
        for warning in result.warnings.difference(validation_warnings) {
            warnings.emit(Diagnostic::message(format!(
                "{label}: {}",
                sanitize_display(warning)
            )));
        }
        match format {
            OutputFormat::Json if by_group => {
                json.push(serde_json::json!({"group":name,"report":result}));
            }
            OutputFormat::Json => writeln!(writer, "{}", serde_json::to_string(&result)?)?,
            _ => render(&label, &result, ctx, format, writer)?,
        }
    }
    if by_group && matches!(format, OutputFormat::Json) {
        writeln!(writer, "{}", serde_json::to_string(&json)?)?;
    }
    Ok(if unvaluable == 0 {
        ReturnsOutcome::Complete
    } else {
        ReturnsOutcome::Partial { unvaluable, total }
    })
}

fn render(
    label: &str,
    r: &Performance,
    ctx: &DisplayContext,
    format: &OutputFormat,
    writer: &mut impl Write,
) -> Result<()> {
    let q = &r.request;
    let (start, end, ccy) = (q.start, q.end, q.currency.as_str());
    let csv = matches!(format, OutputFormat::Csv);
    if !csv {
        writeln!(
            writer,
            "{label}  {start} through {end}  {}  {ccy}  {:?}",
            q.timezone, q.treatment
        )?;
    }
    let mut row = |metric: &str, value: String, unit: &str| -> Result<()> {
        if csv {
            writeln!(
                writer,
                "{},{start},{end},{},{},{}",
                csv_escape(label),
                csv_escape(unit),
                csv_escape(metric),
                csv_escape(&value)
            )?;
        } else {
            writeln!(writer, "  {metric:<30} {value:>18} {unit}")?;
        }
        Ok(())
    };
    for (name, n) in [
        ("Opening", &r.opening),
        ("Deposits", &r.deposits),
        ("Withdrawals", &r.withdrawals),
        ("Dividends", &r.dividends),
        ("Interest", &r.interest),
        ("Fees", &r.fees),
        ("Taxes", &r.taxes),
        (
            "Booked realized gains",
            &(&r.realized_gains - &r.derived_gains),
        ),
        ("Derived realized gains", &r.derived_gains),
        ("Unrealized and other change", &r.market_change),
        ("Closing", &r.closing),
        ("Net profit", &r.net_profit),
        ("Costs added back", &r.add_back),
        ("Selected profit", &r.profit),
    ] {
        row(name, format.amount(ctx, n, ccy), ccy)?;
    }
    for (account, n) in &r.income {
        row(account, format.amount(ctx, n, ccy), ccy)?;
    }
    row(
        "FX effect",
        r.fx.as_ref()
            .map_or_else(|| "n/a".into(), |n| format.amount(ctx, n, ccy)),
        ccy,
    )?;
    for (asset, n) in &r.local_gains {
        let unit = &r.denominations[asset];
        row(
            &format!("{asset} native gain"),
            format.amount(ctx, n, unit),
            unit,
        )?;
    }
    let twr = r.twr.as_ref().map_or_else(
        || "n/a".to_string(),
        |n| format!("{:.2}", (n * Number::from(100)).round_dp(2)),
    );
    row("Period TWR", twr, "%")?;
    row("Period MWR (estimate)", fmt_rate(r.period_mwr), "%")?;
    row("Annualized TWR (estimate)", fmt_rate(r.annualized_twr), "%")?;
    row("Annualized XIRR (estimate)", fmt_rate(r.xirr), "%")?;
    Ok(())
}
