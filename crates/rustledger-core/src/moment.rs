//! Calendar-only entries and timed executions have different semantics.
//! There is deliberately no implicit ordering across the two kinds.
use crate::{Directive, MetaValue, Metadata, NaiveDate, Number};
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A moment: a date with no time, or an exact instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Moment {
    /// A day, with no time: its date is the same in every time zone.
    Date(NaiveDate),
    /// An exact instant, whose date depends on the time zone.
    Instant(jiff::Timestamp),
}

impl Moment {
    /// The moment's date in `tz`: a [`Moment::Date`] as is, an instant
    /// converted.
    #[must_use]
    pub fn date_in(&self, tz: &jiff::tz::TimeZone) -> NaiveDate {
        match self {
            Self::Date(d) => *d,
            Self::Instant(ts) => tz.to_datetime(*ts).date(),
        }
    }
}

impl std::fmt::Display for Moment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Date(d) => write!(f, "{d}"),
            Self::Instant(ts) => write!(f, "{ts}"),
        }
    }
}

impl std::str::FromStr for Moment {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s.len() == 10 {
            return s
                .parse::<NaiveDate>()
                .map(Self::Date)
                .map_err(|e| format!("invalid date {s:?}: {e}"));
        }
        // Jiff maps :60 to :59. This would silently reorder executions.
        if s.split_once(['T', 't', ' ']).is_some_and(|(_, time)| {
            time.as_bytes().get(5..8) == Some(b":60") || time.as_bytes().get(4..6) == Some(b"60")
        }) {
            return Err("unsupported leap second. Supply a resolved UTC instant".into());
        }
        let instant = s
            .parse::<Timestamp>()
            .map_err(|e| format!("invalid instant {s:?}: {e}"))?;
        // Timestamp parses the numeric offset but ignores bracketed zones.
        if s.contains('[') {
            let pieces = jiff::fmt::temporal::Pieces::parse(s).map_err(|e| e.to_string())?;
            if let Some(zone) = pieces.to_time_zone().map_err(|e| e.to_string())?
                && pieces.to_numeric_offset() != Some(zone.to_offset(instant))
            {
                return Err(format!("source offset disagrees with time zone in {s:?}"));
            }
        }
        Ok(Self::Instant(instant))
    }
}

impl Serialize for Moment {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Moment {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Moment {
    /// Resolve a source clock reading only if its zone defines one instant.
    /// Ambiguous autumn times and nonexistent spring times need source evidence.
    pub fn from_local(local: jiff::civil::DateTime, zone: &TimeZone) -> Result<Self, jiff::Error> {
        zone.to_ambiguous_timestamp(local)
            .unambiguous()
            .map(Self::Instant)
    }

    /// The fixed booking day, independent of any report.
    #[must_use]
    pub fn utc_date(self) -> NaiveDate {
        self.date_in(&TimeZone::UTC)
    }

    /// Read a journal timestamp, retaining its original spelling in metadata.
    pub fn from_metadata(date: NaiveDate, meta: &Metadata) -> Result<Self, String> {
        match meta.get("executed_at") {
            None => Ok(Self::Date(date)),
            Some(MetaValue::String(raw)) => {
                let moment = raw.parse::<Self>()?;
                if !matches!(moment, Self::Instant(_)) {
                    return Err("executed_at requires a timestamp with Z or an offset".into());
                }
                Ok(moment)
            }
            _ => Err("expected quoted timestamp for executed_at".into()),
        }
    }
}

impl Directive {
    /// Original execution moment for transactions or observation time for prices.
    pub fn moment(&self) -> Result<Moment, String> {
        match self {
            Self::Transaction(_) | Self::Price(_) => {
                if let Self::Transaction(tx) = self
                    && let Some(key) = tx.execution()
                {
                    return key.moment();
                }
                Moment::from_metadata(self.date(), self.meta())
            }
            _ => Ok(Moment::Date(self.date())),
        }
    }
}

/// A numeric exchange identifier compares by value even if written as text.
/// Textual identifiers retain their exact spelling.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, Hash)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
enum Identifier {
    Numeric(usize, String),
    Text(String),
    Absent,
}

fn identifier(meta: &Metadata, name: &str) -> Result<Identifier, String> {
    let value = match meta.get(name) {
        None => return Ok(Identifier::Absent),
        Some(MetaValue::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(MetaValue::Number(n)) if n.is_integer() && *n >= Number::ZERO => n.trunc().to_string(),
        _ => {
            return Err(format!(
                "{name} must be a nonempty string or a nonnegative integer"
            ));
        }
    };
    if value.bytes().all(|b| b.is_ascii_digit()) {
        let v = value.trim_start_matches('0');
        Ok(Identifier::Numeric(v.len(), v.to_owned()))
    } else if name == "execution_sequence" {
        Err("execution_sequence must contain only digits".into())
    } else {
        Ok(Identifier::Text(value))
    }
}

/// Timed events sort by UTC, then by the three tie breakers in declaration order.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, Hash)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct ExecutionKey {
    // A sequenced calendar day has no implied instant, even at midnight.
    utc_nanoseconds: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature="rkyv", rkyv(with=rkyv::with::Map<crate::AsNaiveDate>))]
    day: Option<NaiveDate>,
    // At an identical instant the incoming asset must exist before a
    // disposal. Normal fills still use sequence, execution ID and event ID.
    ordinary: bool,
    sequence: Identifier,
    execution: Identifier,
    internal: Identifier,
}

impl ExecutionKey {
    /// Read and validate a timed entry before admitting it to the ledger.
    pub fn read(d: &Directive) -> Result<Option<Box<Self>>, String> {
        if let Directive::Transaction(tx) = d
            && let Some(key) = tx.execution()
        {
            return Ok(Some(Box::new(key.clone())));
        }
        Self::from_metadata(d.date(), d.meta())
    }

    /// Build the same ordering key for a transaction during booking.
    pub fn from_metadata(date: NaiveDate, meta: &Metadata) -> Result<Option<Box<Self>>, String> {
        let (utc_nanoseconds, day) = match Moment::from_metadata(date, meta)? {
            Moment::Instant(t) => (Some(t.as_nanosecond()), None),
            Moment::Date(day)
                if meta.contains_key("execution_sequence") || meta.contains_key("execution_id") =>
            {
                (None, Some(day))
            }
            Moment::Date(_) => return Ok(None),
        };
        Ok(Some(Box::new(Self {
            utc_nanoseconds,
            day,
            ordinary: !meta.contains_key("transfer_receipt"),
            sequence: identifier(meta, "execution_sequence")?,
            execution: identifier(meta, "execution_id")?,
            internal: match meta.get("event_id") {
                Some(MetaValue::String(id)) if !id.trim().is_empty() => {
                    Identifier::Text(id.clone())
                }
                None => Identifier::Absent,
                _ => return Err("event_id must be a nonempty string".into()),
            },
        })))
    }
}

/// Entries with a known instant or an explicit within-day order.
pub fn has_execution(meta: &Metadata) -> bool {
    meta.contains_key("executed_at")
        || meta.contains_key("execution_sequence")
        || meta.contains_key("execution_id")
}

/// Order within a booking day. An unspecified sequence follows explicit
/// calendar sequences. Ordinary days stay in source order without a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExecutionOrder<T> {
    /// An incoming date-only transfer is available on its receipt day.
    Receipt,
    /// Date-only executions with source order information.
    Sequenced(T),
    /// Calendar entries without a more precise execution order.
    Unspecified,
    /// Timed executions compare by instant and then by identifiers.
    Timed(T),
}

/// Ordering suffix for directives already validated by the loader.
#[must_use]
pub fn execution_key(d: &Directive) -> ExecutionOrder<Box<ExecutionKey>> {
    if has_execution(d.meta())
        && let Ok(Some(key)) = ExecutionKey::read(d)
    {
        return if key.day.is_some() {
            ExecutionOrder::Sequenced(key)
        } else {
            ExecutionOrder::Timed(key)
        };
    }
    if d.meta().contains_key("transfer_receipt") {
        ExecutionOrder::Receipt
    } else {
        ExecutionOrder::Unspecified
    }
}

impl<'a> ExecutionOrder<&'a LotOrigin> {
    pub(crate) fn lot(origin: Option<&'a LotOrigin>) -> Self {
        match origin {
            Some(o @ LotOrigin::Fill(key, _)) if key.day.is_some() => Self::Sequenced(o),
            Some(o @ LotOrigin::Fill(..)) => Self::Timed(o),
            _ => Self::Unspecified,
        }
    }
}

impl ExecutionKey {
    /// Original day or absolute UTC instant, independent of the report.
    pub fn moment(&self) -> Result<Moment, String> {
        match (self.utc_nanoseconds, self.day) {
            (Some(ns), None) => Timestamp::from_nanosecond(ns)
                .map(Moment::Instant)
                .map_err(|e| e.to_string()),
            (None, Some(day)) => Ok(Moment::Date(day)),
            _ => Err("expected one execution day or instant".into()),
        }
    }

    /// Key before the permanent event ID is used to break a tie.
    #[must_use]
    pub fn without_id(&self) -> Self {
        Self {
            internal: Identifier::Absent,
            ..self.clone()
        }
    }

    /// A permanent ID, when assigned.
    #[must_use]
    pub fn event_id(&self) -> Option<&str> {
        if let Identifier::Text(id) = &self.internal {
            Some(id)
        } else {
            None
        }
    }

    /// Source sequence for this execution (canonical digits).
    #[must_use]
    pub fn sequence(&self) -> Option<&str> {
        self.sequence.text()
    }

    /// Exchange execution identifier, separate from the event ID.
    #[must_use]
    pub fn execution_id(&self) -> Option<&str> {
        self.execution.text()
    }
}

impl Identifier {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            Self::Numeric(_, n) => Some(if n.is_empty() { "0" } else { n }),
            Self::Absent => None,
        }
    }
}

/// Acquisition history travels with the lot, independently of its user label.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum LotOrigin {
    /// Averaging has removed the individual acquisition dates.
    Pooled,
    /// Original fill and posting within it.
    Fill(ExecutionKey, u64),
}

impl LotOrigin {
    /// The original execution moment, if still available.
    #[must_use]
    pub fn moment(&self) -> Option<Moment> {
        match self {
            Self::Pooled => None,
            Self::Fill(key, _) => key.moment().ok(),
        }
    }
}

impl crate::CostSpec {
    /// Save a journal selector before booking replaces it with the matched lot.
    /// A fixed lot origin or an explicit pool is already a booking decision.
    pub fn save_selector(&self, meta: &mut crate::MetaMap) -> bool {
        use crate::CostNumber;
        if self.origin.is_some() || self.merge {
            return false;
        }
        let (per, total) = match &self.number {
            Some(CostNumber::PerUnit { value }) => (Some(value), None),
            Some(CostNumber::Total { value }) => (None, Some(value)),
            Some(CostNumber::Compound { per_unit, total }) => (Some(per_unit), Some(total)),
            Some(CostNumber::PerUnitFromTotal(_)) => return false,
            None => (None, None),
        };
        if let Some(n) = per {
            meta.insert("selector_number", MetaValue::Number(n.clone()));
        }
        if let Some(n) = total {
            meta.insert("selector_total", MetaValue::Number(n.clone()));
        }
        if let Some(c) = &self.currency {
            meta.insert("selector_currency", MetaValue::Currency(c.clone()));
        }
        if let Some(d) = self.date {
            meta.insert("selector_date", MetaValue::Date(d));
        }
        if let Some(l) = &self.label {
            meta.insert("selector_label", MetaValue::String(l.clone()));
        }
        true
    }
}

impl crate::Posting {
    /// Carry acquisition information through text and plugin interfaces
    /// that store custom posting fields as metadata.
    #[must_use]
    pub fn wire_metadata(&self) -> std::borrow::Cow<'_, Metadata> {
        let mut meta = std::borrow::Cow::Borrowed(&*self.meta);
        if let Some(origin) = self.cost.as_ref().and_then(|c| c.origin.as_ref()) {
            let text = serde_json::to_string(origin).expect("serializable lot origin");
            meta.to_mut().insert("lot_origin", MetaValue::String(text));
        }
        meta
    }
}

impl crate::Transaction {
    /// Set all execution fields together. Invalid IDs leave the transaction
    /// unchanged. Pass digit strings to support sequences wider than u64.
    pub fn set_execution(
        &mut self,
        instant: Timestamp,
        sequence: Option<&str>,
        execution_id: Option<&str>,
        event_id: &str,
    ) -> Result<(), String> {
        let mut meta = self.meta.clone();
        let date = Moment::Instant(instant).utc_date();
        meta.insert("executed_at", MetaValue::String(instant.to_string()));
        meta.insert("event_id", MetaValue::String(event_id.to_owned()));
        for (field, id) in [
            ("execution_sequence", sequence),
            ("execution_id", execution_id),
        ] {
            if let Some(id) = id {
                meta.insert(field, MetaValue::String(id.to_owned()));
            } else {
                meta.remove(field);
            }
        }
        let key = ExecutionKey::from_metadata(date, &meta)?;
        self.meta = meta;
        self.date = date;
        self.replace_execution(key);
        Ok(())
    }

    /// Decode typed fields when a transaction enters from journal text.
    pub fn decode_timeline(&mut self) -> Result<(), String> {
        self.refresh_execution()?;
        for p in &mut self.postings {
            if let Some(raw) = p.value.meta.remove("lot_origin") {
                let MetaValue::String(raw) = raw else {
                    return Err("expected quoted lot_origin".into());
                };
                let cost = p.value.cost.as_mut().ok_or("lot_origin requires a cost")?;
                let origin: LotOrigin =
                    serde_json::from_str(&raw).map_err(|e| format!("invalid lot_origin: {e}"))?;
                if let LotOrigin::Fill(key, _) = &origin {
                    let when = key.moment()?;
                    if cost.date != Some(when.utc_date()) {
                        return Err("lot_origin disagrees with acquisition date".into());
                    }
                }
                if matches!(origin, LotOrigin::Pooled) && cost.date.is_some() {
                    return Err("a pooled lot cannot have an acquisition date".into());
                }
                cost.origin = Some(Box::new(origin));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Transaction;

    #[test]
    fn execution_edit_is_atomic_and_round_trips() {
        let mut tx = Transaction::new("2026-01-02".parse().unwrap(), "Fill");
        let at = "2026-01-02T00:01:02.000000003+02:00".parse().unwrap();
        tx.set_execution(at, Some("00042"), Some("a"), "id")
            .unwrap();
        assert_eq!(tx.date.to_string(), "2026-01-01");
        let decoded: Transaction =
            serde_json::from_str(&serde_json::to_string(&tx).unwrap()).unwrap();
        assert_eq!(decoded.execution(), tx.execution());
        assert_eq!(decoded.execution().unwrap().sequence(), Some("42"));
        assert!(tx.set_execution(at, Some("-1"), None, "b").is_err());
        assert_eq!(tx, decoded);
        tx.set_execution(at, None, None, "id").unwrap();
        assert_eq!(tx.execution().unwrap().sequence(), None);
        assert_eq!(tx.execution().unwrap().execution_id(), None);
    }
}
