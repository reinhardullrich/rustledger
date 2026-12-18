- **Timestamped trades, prices and transfers**: Book executions in UTC with
  deterministic tie breakers. Track a pending transfer, one receipt or a
  return with the original lot basis. Select a daily reporting timezone with
  `report --timezone` and preserve source clock readings during CSV import.
  Save missing event IDs to a new journal with `rledger assign-ids`.
  Preserve fill order through transfers and include internal movements
  in portfolio value while the asset is in transit.
  Check transfer funding against booked balances and padding, retain
  destination evidence and recalculate inferred lots on reload.
  Preserve balance adjustments across reporting timezones. Order date-only
  fills by sequence or execution ID and import integer Unix timestamps.
  Validate timestamped balances, bracketed timezones and transfer endpoints.
  Keep distinct timed CSV fills and preserve partial selectors, calculated
  settlements and grouped fees when rebooking a journal. Require explicit
  intent for uncosted withdrawals and short covers. Preserve explicit
  acquisition dates through corrections. Match CSV rows across timezone
  corrections and check all transfer accounts before reporting.
  Reapply numeric lot constraints and update generated transit opening
  dates after historical edits. Check uncosted funding separately. Reject
  unmatched transfer lots, misplaced execution fields and conflicting CSV
  event IDs.
