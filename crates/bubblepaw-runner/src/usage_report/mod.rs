//! Request-usage reports and JSONL export. Rows come from the authoritative store;
//! cost is computed here, at read time, from the dated table in `crate::pricing`.
use crate::pricing::{PriceTable, instant};
use anyhow::{Context, Result};
use bubblepaw_core::{RequestKind, RequestUsage, Store};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::{collections::BTreeMap, io::Write, path::Path};

pub const SCHEMA: &str = "bubblepaw.usage.v1";

/// One `usage export` line. Field order is the wire order.
#[derive(Serialize)]
struct ExportRow<'a> {
    schema: &'static str,
    request_id: &'a str,
    /// UTC with nanoseconds: a fixed 30-character RFC 3339 shape, precision kept.
    timestamp: String,
    session_id: &'a str,
    run_id: Option<&'a str>,
    provider: &'a str,
    account: &'a str,
    model: &'a str,
    kind: RequestKind,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: Option<u64>,
    failed: bool,
    cost_usd: Option<f64>,
    price_date: Option<&'a str>,
}

/// Validate a `--since` bound and normalise it to UTC with nanoseconds, so readers compare one format.
pub fn since_rfc3339(value: &str) -> Result<String> {
    let time = chrono::DateTime::parse_from_rfc3339(value)
        .with_context(|| format!("--since must be an RFC 3339 time, got {value:?}"))?;
    Ok(time
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Nanos, true))
}

/// Retained rows, read without opening a host. A data directory with no chats yet has no usage.
pub fn load(
    data_dir: &Path,
    session: Option<&str>,
    since: Option<&str>,
) -> Result<Vec<RequestUsage>> {
    let rows = if data_dir.join("chats").is_dir() {
        Store::read_request_usage_data_dir(data_dir)?
    } else {
        Vec::new()
    };
    Ok(select(rows, session, since))
}

/// Rows for one session (exact match) and at or after `since`, compared as instants.
/// `since` is already validated RFC 3339; the bound is inclusive.
pub fn select(
    rows: Vec<RequestUsage>,
    session: Option<&str>,
    since: Option<&str>,
) -> Vec<RequestUsage> {
    let bound = since.and_then(instant);
    rows.into_iter()
        .filter(|row| session.is_none_or(|session| row.session_id == session))
        .filter(|row| {
            bound.is_none_or(|bound| instant(&row.created_at).is_some_and(|at| at >= bound))
        })
        .collect()
}

/// Time order by instant, then request id, so rows written with `Z` and `+01:00` forms tie correctly.
fn in_order(rows: &[RequestUsage]) -> Vec<&RequestUsage> {
    let mut ordered: Vec<&RequestUsage> = rows.iter().collect();
    ordered.sort_by(|a, b| {
        instant(&a.created_at)
            .cmp(&instant(&b.created_at))
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    ordered
}

fn utc_timestamp(value: &str) -> String {
    instant(value).map_or_else(
        || value.to_owned(),
        |at| at.to_rfc3339_opts(SecondsFormat::Nanos, true),
    )
}

fn export_row<'a>(row: &'a RequestUsage, prices: &'a PriceTable) -> ExportRow<'a> {
    let cost = prices.usage_cost(&row.model, &row.usage, instant(&row.created_at));
    ExportRow {
        schema: SCHEMA,
        request_id: &row.request_id,
        timestamp: utc_timestamp(&row.created_at),
        session_id: &row.session_id,
        run_id: row.run_id.as_deref(),
        provider: &row.provider,
        account: &row.account,
        model: &row.model,
        kind: row.kind,
        input_tokens: row.usage.input_tokens,
        cache_read_tokens: row.usage.cache_read_tokens,
        cache_creation_tokens: row.usage.cache_creation_tokens,
        output_tokens: row.usage.output_tokens,
        reasoning_tokens: row.usage.reasoning_tokens,
        failed: row.failed,
        cost_usd: cost,
        price_date: cost.map(|_| prices.checked.as_str()),
    }
}

/// One JSON object per request, ordered by time. No rows write nothing at all.
pub fn write_jsonl(rows: &[RequestUsage], prices: &PriceTable, mut out: impl Write) -> Result<()> {
    for row in in_order(rows) {
        serde_json::to_writer(&mut out, &export_row(row, prices))?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// Sums for one group. `cost_usd` is null while any request in the group is unpriced:
/// a partial sum is never reported as a total.
#[derive(Clone, Debug, Serialize)]
pub struct Totals {
    pub requests: u64,
    pub failed_requests: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub priced_cost_usd: f64,
    pub unpriced_requests: u64,
}

impl Default for Totals {
    fn default() -> Self {
        Self {
            requests: 0,
            failed_requests: 0,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: None,
            cost_usd: Some(0.0),
            priced_cost_usd: 0.0,
            unpriced_requests: 0,
        }
    }
}

impl Totals {
    fn add(&mut self, row: &RequestUsage, cost: Option<f64>) {
        self.requests += 1;
        self.failed_requests += u64::from(row.failed);
        self.input_tokens = self.input_tokens.saturating_add(row.usage.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(row.usage.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(row.usage.cache_creation_tokens);
        self.output_tokens = self.output_tokens.saturating_add(row.usage.output_tokens);
        self.reasoning_tokens = match (self.reasoning_tokens, row.usage.reasoning_tokens) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or_default().saturating_add(b.unwrap_or_default())),
        };
        match cost {
            Some(cost) => self.priced_cost_usd += cost,
            None => self.unpriced_requests += 1,
        }
        self.cost_usd = (self.unpriced_requests == 0).then_some(self.priced_cost_usd);
    }
}

#[derive(Serialize)]
pub struct Group {
    pub key: String,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Serialize)]
pub struct Report {
    pub basis: &'static str,
    pub price_date: String,
    pub since: Option<String>,
    pub session: Option<String>,
    pub totals: Totals,
    pub by_session: Vec<Group>,
    pub by_model: Vec<Group>,
    pub by_provider: Vec<Group>,
    pub by_day: Vec<Group>,
}

fn groups(map: BTreeMap<String, Totals>) -> Vec<Group> {
    map.into_iter()
        .map(|(key, totals)| Group { key, totals })
        .collect()
}

/// Grouped totals by session, model, provider and UTC day, priced at read time.
pub fn report(
    rows: &[RequestUsage],
    prices: &PriceTable,
    since: Option<&str>,
    session: Option<&str>,
) -> Report {
    let mut totals = Totals::default();
    let mut by_session = BTreeMap::<String, Totals>::new();
    let mut by_model = BTreeMap::<String, Totals>::new();
    let mut by_provider = BTreeMap::<String, Totals>::new();
    let mut by_day = BTreeMap::<String, Totals>::new();
    for row in rows {
        let at = instant(&row.created_at);
        let cost = prices.usage_cost(&row.model, &row.usage, at);
        let day = at.map_or_else(
            || "unknown".to_owned(),
            |at| at.format("%Y-%m-%d").to_string(),
        );
        totals.add(row, cost);
        by_session
            .entry(row.session_id.clone())
            .or_default()
            .add(row, cost);
        by_model
            .entry(row.model.clone())
            .or_default()
            .add(row, cost);
        by_provider
            .entry(row.provider.clone())
            .or_default()
            .add(row, cost);
        by_day.entry(day).or_default().add(row, cost);
    }
    Report {
        basis: "authoritative request records, as retained (not an all-time bill); cost is computed at read time from the dated price table, and a request with no published rate is unpriced, never estimated",
        price_date: prices.checked.clone(),
        since: since.map(str::to_owned),
        session: session.map(str::to_owned),
        totals,
        by_session: groups(by_session),
        by_model: groups(by_model),
        by_provider: groups(by_provider),
        by_day: groups(by_day),
    }
}

#[cfg(test)]
mod tests;
