// SPDX-License-Identifier: AGPL-3.0-only
//! The "Analytics" screen.
//!
//! One screen for all mail: what arrived and how fast it was answered, how
//! outreach goes, whether the mailing base grows, whether emails arrive and what
//! sites send. Each section used to have its own count: here they are side by side, over
//! one and the same period, and every number stands against the same number for
//! the previous period: "a hundred emails" says nothing until you know that
//! a month ago there were fifty.
//!
//! The screen is built from blocks of three kinds: tiles, a chart, a table
//! (`crate::analytics`). A tab is a list of blocks; the file export
//! is made from the same list, so the file has the same numbers as the screen.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::{Deserialize, Serialize};

use super::{AppState, LangQuery, asset_version, current_user, page_context, remember_locale, render_error, resolve_locale};
use crate::analytics::{self as math, Block, Bucket, Cell, Mark, Mode, Note, Row, Series, Table, Tally, Ticks, Tile, Tiles, Words};
use crate::i18n;
use crate::store::Store;
use crate::store::analytics::{ByDay, Span};

/// The screen's tabs, in the order they stand.
pub const TABS: [&str; 7] = ["mail", "team", "outreach", "mailings", "delivery", "sites", "assist"];

/// The team tab: only someone with a shared mailbox sees it.
const TEAM: &str = "team";

/// The assistant tab: seen by whoever has it connected or whose assistant has worked at least once.
const ASSIST: &str = "assist";

/// How many rows in the "top by…" tables: more is no longer an overview.
const TOP: i64 = 10;

/// After how many days without opens a subscriber counts as dormant.
const SLEEP_DAYS: i64 = 90;

#[derive(Debug, Default, Deserialize)]
pub struct Ask {
    /// Which tab. Empty or an unknown word means the first.
    #[serde(default)]
    pub tab: String,
    /// Over how many days: one of `PERIODS`.
    #[serde(default, deserialize_with = "super::maybe")]
    pub days: Option<i64>,
    #[serde(default)]
    pub lang: Option<String>,
    /// The result of an action, as a dictionary key: "report turned on", "report placed".
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
}

impl Ask {
    fn tab(&self) -> &'static str {
        TABS.iter().copied().find(|tab| *tab == self.tab).unwrap_or(TABS[0])
    }

    fn days(&self) -> i64 {
        self.days.filter(|days| math::PERIODS.contains(days)).unwrap_or(math::DEFAULT_PERIOD)
    }
}

/// The period we count over: the bounds, the previous equal period and the chart columns.
struct Frame {
    span: Span,
    before: Span,
    buckets: Vec<Bucket>,
    marks: Vec<Mark>,
    /// "Last 30 days": the total's heading.
    title: String,
}

/// The period in words: "30 days", "year".
fn period_words(days: i64, dict: &crate::when::Dict) -> String {
    if days >= 365 { dict.get("stats_period_year").cloned().unwrap_or_default() } else { i18n::plural(dict, "count_days", days) }
}

fn frame(days: i64, dict: &crate::when::Dict) -> Frame {
    // Days are the person's local days: "yesterday" ends at their midnight.
    let now = crate::when::Local::now();
    let shift = i64::from(now.offset().local_minus_utc());
    frame_ending(days, (now.timestamp() + shift).div_euclid(86_400), shift, dict)
}

/// A period of `days` days ending on local day `last`.
fn frame_ending(days: i64, last: i64, shift: i64, dict: &crate::when::Dict) -> Frame {
    let span = Span { from: (last - days + 1) * 86_400 - shift, to: (last + 1) * 86_400 - shift, shift };
    let buckets = math::buckets(days, last);
    Frame {
        span,
        before: span.before(),
        marks: math::marks(&buckets, dict),
        buckets,
        title: dict.get("stats_for").cloned().unwrap_or_default().replace("{period}", &period_words(days, dict)),
    }
}

/// The week for the report email: each tab's main numbers over the seven days
/// ending on day `last`, and those days themselves in words.
///
/// The email gets only sections where something happened during the week: "Site
/// emails" made only of zeros are of no use to a person whose sites were silent.
/// Mail always: a quiet week is news too.
pub(crate) fn week(
    store: &Store,
    user_id: i64,
    last: i64,
    shift: i64,
    dict: &crate::when::Dict,
    locale: &'static str,
) -> anyhow::Result<(Vec<crate::report::Section>, String)> {
    let w = Words { dict, locale };
    let f = frame_ending(7, last, shift, dict);
    let mut sections = Vec::new();
    for tab in TABS {
        let tiles = blocks_of(store, user_id, tab, &f, &w)?.into_iter().find_map(|block| match block {
            Block::Tiles(tiles) => Some(tiles.tiles),
            _ => None,
        });
        match tiles {
            Some(tiles) if tab == TABS[0] || tiles.iter().any(|tile| !tile.zero) => sections.push(crate::report::Section { title: w.get(&format!("stats_tab_{tab}")), tiles }),
            _ => {}
        }
    }
    Ok((sections, format!("{} — {}", math::day_words(last - 6, dict), math::day_words(last, dict))))
}

pub async fn page(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(ask): Query<Ask>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let query = LangQuery { lang: ask.lang.clone() };
    let locale = resolve_locale(&jar, &headers, &query);
    let ctx = page_context(locale, &jar);
    let jar = remember_locale(jar, &query, locale);

    let (tab, days) = (ask.tab(), ask.days());
    let f = frame(days, &ctx.dict);
    // Which days went into the period: "Sep 12 – Oct 11".
    let range = format!("{} — {}", crate::when::date_short(f.span.from, &ctx.dict), crate::when::date_short(f.span.to - 1, &ctx.dict));
    let blocks = match count(&state, user.id, tab, f, &ctx).await {
        Ok(blocks) => blocks,
        Err(e) => return render_error(e),
    };
    match build(&state, &user, &ctx, tab, days, &range, &blocks, &ask) {
        Ok(html) => (jar, Html(html)).into_response(),
        Err(e) => render_error(e),
    }
}

/// A mailbox the report can be placed into.
#[derive(Serialize)]
struct ReportBox {
    id: i64,
    label: String,
    tone: i64,
}

#[derive(Debug, Deserialize)]
pub struct ReportForm {
    /// `on` sends it, `off` does not, `now` places it now.
    #[serde(default)]
    pub action: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub account_id: i64,
    /// Where to return: the tab and period it was pressed from.
    #[serde(default)]
    pub tab: String,
    #[serde(default, deserialize_with = "super::maybe")]
    pub days: Option<i64>,
}

/// The weekly report: turn on, turn off, place now.
pub async fn report(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<ReportForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let back = |note: &str, key: &str| {
        let ask = Ask { tab: form.tab.clone(), days: form.days, ..Ask::default() };
        let mut parts = vec![format!("{note}={key}")];
        if ask.tab() != TABS[0] {
            parts.push(format!("tab={}", ask.tab()));
        }
        if ask.days() != math::DEFAULT_PERIOD {
            parts.push(format!("days={}", ask.days()));
        }
        Redirect::to(&format!("/analytics?{}", parts.join("&"))).into_response()
    };
    let store = &state.store;

    if form.action == "off" {
        return match crate::report::turn_off(store, user.id) {
            Ok(()) => back("saved", "weekly_off_done"),
            Err(e) => render_error(e),
        };
    }
    // An email can be placed only into a mailbox the person may work with:
    // someone who only reads a mailbox has nothing to write into it with.
    let writable = matches!(store.access_level(user.id, form.account_id), Ok(Some(level)) if level != "read");
    if !writable {
        return back("failed", "weekly_no_box");
    }
    let zone = jar.get(crate::when::ZONE_COOKIE).map(|cookie| cookie.value().to_string()).unwrap_or_default();
    match form.action.as_str() {
        "on" => match crate::report::turn_on(store, user.id, form.account_id, &zone) {
            Ok(()) => back("saved", "weekly_on_done"),
            Err(e) => render_error(e),
        },
        // Now means the last seven days, counting today: to see what the report will be like.
        "now" => {
            let (today, _, shift) = crate::report::local_now(crate::when::parse_zone(&zone));
            match crate::report::deliver(store, &state.key, &state.imap, user.id, form.account_id, today, shift).await {
                Ok(()) => back("saved", "weekly_now_done"),
                Err(e) => {
                    tracing::warn!("requested report not delivered: {e:#}");
                    back("failed", "weekly_failed")
                }
            }
        }
        _ => back("failed", "weekly_failed"),
    }
}

/// Computes a tab's blocks, off to the side of the request flow.
///
/// A year's report over a big mailbox is a second of database work. It goes
/// over its own connection (`Store::with_reader`) and in its own thread: neither other
/// requests nor background mail wait for it. The period is computed in advance, still in
/// the person's request: in another thread their zone is no longer there.
async fn count(state: &AppState, user_id: i64, tab: &'static str, f: Frame, ctx: &super::PageContext) -> anyhow::Result<Vec<Block>> {
    let (store, dict, locale) = (state.store.clone(), ctx.dict.clone(), ctx.locale);
    tokio::task::spawn_blocking(move || blocks_of(&store, user_id, tab, &f, &Words { dict: &dict, locale })).await?
}

/// A header link: a tab or a period.
#[derive(Serialize)]
struct Link {
    key: String,
    label: String,
    href: String,
    on: bool,
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    tab: &'static str,
    days: i64,
    range: &str,
    blocks: &[Block],
    ask: &Ask,
) -> anyhow::Result<String> {
    let words = Words { dict: &ctx.dict, locale: ctx.locale };
    // The action result comes as a dictionary key; foreign text in the address does not become words.
    let said = |key: &Option<String>| key.as_deref().and_then(|key| ctx.dict.get(key)).cloned().unwrap_or_default();
    // The report is placed into a mailbox the person may work with.
    let setup = crate::report::setup(&state.store, user.id)?;
    let boxes: Vec<ReportBox> = state
        .store
        .list_accounts(user.id)?
        .into_iter()
        .filter(|account| matches!(state.store.access_level(user.id, account.id), Ok(Some(level)) if level != "read"))
        .map(|account| ReportBox { id: account.id, label: account.email, tone: super::shell::tone_of(account.id) })
        .collect();

    let address = |tab: &str, days: i64| {
        // The default tab and period are not written into the address: `/analytics`
        // is exactly "mail for the month".
        let mut parts = Vec::new();
        if tab != TABS[0] {
            parts.push(format!("tab={tab}"));
        }
        if days != math::DEFAULT_PERIOD {
            parts.push(format!("days={days}"));
        }
        if parts.is_empty() { "/analytics".to_string() } else { format!("/analytics?{}", parts.join("&")) }
    };
    // Someone who works alone has no "Team" tab, just as there is no
    // "Assigned to me" item in the panel: showing them an empty one would be pointless.
    let alone = state.store.team_boxes(user.id)?.is_empty();
    let unaided = !state.store.assistant_ready(user.id) && !state.store.assist_any(user.id)?;
    let tabs: Vec<Link> = TABS
        .iter()
        .filter(|key| !(alone && **key == TEAM && tab != TEAM))
        .filter(|key| !(unaided && **key == ASSIST && tab != ASSIST))
        .map(|key| Link { key: key.to_string(), label: words.get(&format!("stats_tab_{key}")), href: address(key, days), on: *key == tab })
        .collect();
    let periods: Vec<Link> =
        math::PERIODS.iter().map(|n| Link { key: n.to_string(), label: period_words(*n, &ctx.dict), href: address(tab, *n), on: *n == days }).collect();

    let template = state.templates.get_template("analytics.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "analytics"),
        tab => tab,
        days => days,
        tabs => tabs,
        periods => periods,
        period => period_words(days, &ctx.dict),
        range => range,
        export => format!("/analytics/export?tab={tab}&days={days}"),
        blocks => blocks,
        report_on => setup.is_some(),
        report_box => setup.map(|setup| setup.account_id).unwrap_or(0),
        report_boxes => boxes,
        saved => said(&ask.saved),
        failed => said(&ask.failed),
    })?)
}

/// The same numbers as a file: a row for every number on the screen.
pub async fn export(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap, Query(ask): Query<Ask>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: ask.lang.clone() });
    let ctx = page_context(locale, &jar);
    let (tab, days) = (ask.tab(), ask.days());
    let blocks = match count(&state, user.id, tab, frame(days, &ctx.dict), &ctx).await {
        Ok(blocks) => blocks,
        Err(e) => return render_error(e),
    };
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"mailrust-{tab}-{days}d.csv\"")),
        ],
        to_csv(&blocks),
    )
        .into_response()
}

/// The screen's blocks as a "section, row, metric, value" table: such a table
/// is read both by a person in Excel and by a three-line script.
fn to_csv(blocks: &[Block]) -> String {
    // A byte order mark, so that Excel reads non-Latin text correctly.
    let mut out = String::from("\u{feff}section,row,metric,value\r\n");
    let mut line = |section: &str, row: &str, metric: &str, value: &str| {
        out.push_str(&[section, row, metric, value].map(super::admin::cell).join(","));
        out.push_str("\r\n");
    };
    for block in blocks {
        match block {
            Block::Tiles(tiles) => {
                for tile in &tiles.tiles {
                    // A dash on screen is an empty field in the file, not a zero.
                    let value = if tile.blank { String::new() } else { tile.raw.to_string() };
                    line(&tiles.title, &tile.label, "value", &value);
                    if let Some(was) = tile.was {
                        line(&tiles.title, &tile.label, "before", &was.to_string());
                    }
                }
            }
            Block::Chart(chart) => {
                for slot in &chart.slots {
                    for (legend, value) in chart.legend.iter().zip(&slot.values) {
                        line(&chart.title, &slot.name, &legend.label, &value.to_string());
                    }
                }
            }
            Block::Table(table) => {
                for row in &table.rows {
                    for (col, cell) in table.cols.iter().zip(&row.cells) {
                        line(&table.title, &row.name, col, &cell.raw);
                    }
                }
            }
            Block::Note(_) => {}
        }
    }
    out
}

/// A tab as data, for an agent (see `crate::mcp`): the same as the CSV
/// export, only as JSON; labels are in the `locale` language. Days are in the server's zone:
/// an agent has no zone of its own.
pub(crate) async fn report_json(state: &AppState, user_id: i64, tab: &'static str, days: i64, locale: &'static str) -> anyhow::Result<serde_json::Value> {
    use serde_json::json;
    let dict = i18n::dictionary(locale);
    let f = frame(days, &dict);
    let store = state.store.clone();
    let blocks = tokio::task::spawn_blocking(move || blocks_of(&store, user_id, tab, &f, &Words { dict: &dict, locale })).await??;
    let sections: Vec<serde_json::Value> = blocks
        .iter()
        .filter_map(|block| match block {
            Block::Tiles(tiles) => Some(json!({
                "section": tiles.title,
                "figures": tiles.tiles.iter().map(|tile| json!({
                    "name": tile.label,
                    "value": if tile.blank { serde_json::Value::Null } else { json!(tile.raw) },
                    "shown": tile.value,
                    "previous_period": tile.was,
                })).collect::<Vec<_>>(),
            })),
            Block::Table(table) => Some(json!({
                "section": table.title,
                "columns": std::iter::once(table.name.clone()).chain(table.cols.iter().cloned()).collect::<Vec<_>>(),
                "rows": table.rows.iter().map(|row| {
                    std::iter::once(json!(row.name)).chain(row.cells.iter().map(|cell| json!(cell.raw))).collect::<Vec<_>>()
                }).collect::<Vec<_>>(),
            })),
            // By day only over a short period: a model does not need a year by day.
            Block::Chart(chart) if days <= 31 => Some(json!({
                "section": chart.title,
                "series": chart.legend.iter().map(|legend| legend.label.clone()).collect::<Vec<_>>(),
                "days": chart.slots.iter().map(|slot| json!({ "day": slot.name, "values": slot.values })).collect::<Vec<_>>(),
            })),
            Block::Chart(_) => None,
            Block::Note(note) => Some(json!({ "section": note.title, "note": note.hint })),
        })
        .collect();
    Ok(json!({ "section": tab, "days": days, "report": sections }))
}

fn blocks_of(store: &Store, user_id: i64, tab: &str, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    match tab {
        "team" => team(store, user_id, f, w),
        "outreach" => outreach(store, user_id, f, w),
        "mailings" => mailings(store, user_id, f, w),
        "delivery" => delivery(store, user_id, f, w),
        "sites" => sites(store, user_id, f, w),
        "assist" => assist(store, user_id, f, w),
        _ => mail(store, user_id, f, w),
    }
}

// ── Shared by tabs ──────────────────────────────────────────────────────

/// A table with labels from the dictionary.
fn table(key: &'static str, w: &Words, title: &str, name: &str, cols: &[&str], rows: Vec<Row>, span: &'static str) -> Table {
    Table {
        key,
        title: w.get(title),
        name: w.get(name),
        cols: cols.iter().map(|col| w.get(col)).collect(),
        rows,
        empty: w.get("stats_empty"),
        span,
        ..Table::default()
    }
}

/// A "name, how many, what share of the whole" row.
fn part_row(name: String, count: i64, whole: i64, w: &Words) -> Row {
    Row { name, cells: vec![Cell::count(count, w), Cell::share(count, whole)], ..Row::default() }
}

/// A section that has not been used yet: one line and a link to it.
fn note(key: &'static str, w: &Words, title: &str, hint: &str, href: &str, action: &str) -> Vec<Block> {
    vec![Block::Note(Note { key, title: w.get(title), hint: w.get(hint), href: href.to_string(), action: w.get(action) })]
}

/// Moments in time, counted by local days.
fn by_day(times: impl Iterator<Item = i64>, shift: i64) -> ByDay {
    let mut days: BTreeMap<i64, i64> = BTreeMap::new();
    for at in times {
        *days.entry((at + shift).div_euclid(86_400)).or_default() += 1;
    }
    days.into_iter().collect()
}

/// Hours of the day, as chart divisions.
fn hour_marks() -> Vec<Mark> {
    (0..24).map(|hour| Mark::plain(format!("{hour}:00"), format!("{hour:02}:00"))).collect()
}

fn sum(days: &ByDay) -> i64 {
    days.iter().map(|(_, count)| count).sum()
}

fn serie(w: &Words, label: &str, tone: &'static str, f: &Frame, days: &ByDay) -> Series {
    Series { label: w.get(label), tone, values: math::fold(&f.buckets, days) }
}

// ── Mail ────────────────────────────────────────────────────────────────

/// Up to which time a reply counts as which: an hour, four hours, a day, longer.
const WAITS: [(i64, &str); 4] = [(3600, "stats_wait_1h"), (4 * 3600, "stats_wait_4h"), (86_400, "stats_wait_24h"), (i64::MAX, "stats_wait_more")];

fn mail(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    let now = store.mail_counts(user_id, f.span)?;
    let was = store.mail_counts(user_id, f.before)?;
    let waits = store.mail_waits(user_id, f.span)?;
    let waits_was = store.mail_waits(user_id, f.before)?;
    let answered = waits.answered.len() as i64;
    let asked = answered + waits.unanswered;
    let answered_was = waits_was.answered.len() as i64;

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            Tile::count("came", w.get("stats_came"), now.came, was.came, w),
            Tile::count("people", w.get("stats_people"), now.people, was.people, w),
            Tile::count("wrote", w.get("stats_wrote"), now.sent, was.sent, w),
            Tile::time("reply_time", w.get("stats_reply_time"), math::median(&waits.answered), math::median(&waits_was.answered), w),
            Tile::share("replied", w.get("stats_replied"), (answered, asked), (answered_was, answered_was + waits_was.unanswered), w),
            Tile::count("unanswered", w.get("stats_unanswered"), waits.unanswered, waits_was.unanswered, w),
        ],
    })];

    let (came, sent) = store.mail_flow(user_id, f.span)?;
    let flow = [serie(w, "stats_came", "base", f, &came), serie(w, "stats_wrote", "mark", f, &sent)];
    out.push(Block::Chart(math::chart("flow", w.get("stats_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w).at("wide")));

    let kinds = [("people", now.people), ("news", now.news), ("auto", now.auto)];
    let rows = kinds.iter().map(|(kind, count)| part_row(w.get(&format!("kind_{kind}")), *count, now.came, w)).collect();
    out.push(Block::Table(table("kinds", w, "stats_kinds", "stats_col_kind", &["stats_col_letters", "stats_col_share"], rows, "side").with_bars()));

    let rows = store
        .mail_senders(user_id, f.span, TOP)?
        .into_iter()
        .map(|sender| {
            // The name, if there is one and it does not repeat the address; then the address goes under it.
            let named = !sender.name.trim().is_empty() && !sender.name.trim().eq_ignore_ascii_case(&sender.address);
            Row {
                name: if named { sender.name.trim().to_string() } else { sender.address.clone() },
                note: if named { sender.address.clone() } else { String::new() },
                href: format!("/mail?from={}", super::urlencode(&sender.address)),
                cells: vec![Cell::count(sender.count, w), Cell::share(sender.count, now.people)],
                ..Row::default()
            }
        })
        .collect();
    out.push(Block::Table(table("senders", w, "stats_senders", "stats_col_who", &["stats_col_letters", "stats_col_share"], rows, "half").with_bars()));

    let rows = store
        .mail_boxes(user_id, f.span)?
        .into_iter()
        .map(|mailbox| Row {
            name: mailbox.email,
            href: format!("/mail?box_id={}", mailbox.account_id),
            cells: vec![Cell::count(mailbox.came, w), Cell::count(mailbox.sent, w)],
            ..Row::default()
        })
        .collect();
    out.push(Block::Table(table("boxes", w, "stats_boxes", "stats_col_box", &["stats_came", "stats_wrote"], rows, "half").with_bars()));

    let hours = store.mail_hours(user_id, f.span)?;
    let by_hour = [Series { label: w.get("stats_col_letters"), tone: "base", values: hours.to_vec() }];
    out.push(Block::Chart(math::chart("hours", w.get("stats_hours"), &hour_marks(), &by_hour, Mode::Side, Ticks::Every(6), w).at("wide")));

    let mut rows = Vec::new();
    let mut from = 0;
    for (until, key) in WAITS {
        let count = waits.answered.iter().filter(|seconds| **seconds >= from && **seconds < until).count() as i64;
        rows.push(part_row(w.get(key), count, asked, w));
        from = until;
    }
    rows.push(part_row(w.get("stats_wait_none"), waits.unanswered, asked, w));
    let mut speed = table("waits", w, "stats_waits", "stats_col_wait", &["stats_col_letters", "stats_col_share"], rows, "side").with_bars();
    speed.hint = w.get("stats_waits_hint");
    out.push(Block::Table(speed));

    Ok(out)
}

// ── Team ────────────────────────────────────────────────────────────────

fn team(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    let boxes = store.team_boxes(user_id)?;
    if boxes.is_empty() {
        return Ok(note("none", w, "stats_team_none", "stats_team_none_hint", "/settings#mailboxes", "settings_boxes"));
    }
    let people = store.team_members(user_id)?;
    let asks = store.team_requests(user_id, f.span)?;
    let asks_was = store.team_requests(user_id, f.before)?;
    let waits = |asks: &[crate::store::analytics::Request]| asks.iter().filter_map(|ask| ask.wait).collect::<Vec<i64>>();
    let (answered, answered_was) = (waits(&asks), waits(&asks_was));
    let (asked, asked_was) = (asks.len() as i64, asks_was.len() as i64);
    let count_of = |pairs: &[(i64, i64)], id: i64| pairs.iter().find(|(who, _)| *who == id).map(|(_, count)| *count).unwrap_or(0);
    let all = |pairs: &[(i64, i64)]| pairs.iter().map(|(_, count)| count).sum::<i64>();
    let wrote = store.team_wrote(user_id, f.span)?;
    let load = store.team_load(user_id)?;
    let notes = store.team_notes(user_id, f.span)?;
    let notes_was = store.team_notes(user_id, f.before)?;

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            Tile::count("asked", w.get("stats_requests"), asked, asked_was, w),
            Tile::share("replied", w.get("stats_replied"), (answered.len() as i64, asked), (answered_was.len() as i64, asked_was), w),
            Tile::time("first_reply", w.get("stats_first_reply"), math::median(&answered), math::median(&answered_was), w),
            Tile::count("unanswered", w.get("stats_unanswered"), asked - answered.len() as i64, asked_was - answered_was.len() as i64, w),
            // How many conversations are with people: a number for now, it does not depend on the period.
            Tile::plain("load", w.get("stats_in_work"), all(&load), w),
            Tile::count("notes", w.get("stats_notes"), all(&notes), all(&notes_was), w),
        ],
    })];

    // Requests by the day they arrived; replies by the day they left.
    let shift = f.span.shift;
    let flow = [
        serie(w, "stats_requests_flow", "base", f, &by_day(asks.iter().map(|ask| ask.at), shift)),
        serie(w, "stats_answers", "mark", f, &by_day(asks.iter().filter_map(|ask| ask.wait.map(|wait| ask.at + wait)), shift)),
    ];
    out.push(Block::Chart(math::chart("flow", w.get("stats_team_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w).at("wide")));

    let mut rows = Vec::new();
    let mut from = 0;
    for (until, key) in WAITS {
        let count = answered.iter().filter(|seconds| **seconds >= from && **seconds < until).count() as i64;
        rows.push(part_row(w.get(key), count, asked, w));
        from = until;
    }
    rows.push(part_row(w.get("stats_wait_none"), asked - answered.len() as i64, asked, w));
    out.push(Block::Table(table("waits", w, "stats_team_speed", "stats_col_wait", &["stats_col_letters", "stats_col_share"], rows, "side").with_bars()));

    // By person: who wrote how much, how many requests they answered first and how fast.
    let first_by = |id: i64| asks.iter().filter(|ask| ask.by == id).filter_map(|ask| ask.wait).collect::<Vec<i64>>();
    let mut rows: Vec<Row> = people
        .iter()
        .map(|person| {
            let first = first_by(person.id);
            Row {
                name: person.name.clone(),
                cells: vec![
                    Cell::count(count_of(&wrote, person.id), w),
                    Cell::count(first.len() as i64, w),
                    Cell::time(math::median(&first), w),
                    Cell::count(count_of(&load, person.id), w),
                    Cell::count(count_of(&notes, person.id), w),
                ],
                ..Row::default()
            }
        })
        .collect();
    // A reply left, but the client does not know its author: it was sent by another program.
    let elsewhere = first_by(0);
    if !elsewhere.is_empty() {
        rows.push(Row {
            name: w.get("stats_not_here"),
            cells: vec![Cell::share(0, 0), Cell::count(elsewhere.len() as i64, w), Cell::time(math::median(&elsewhere), w), Cell::share(0, 0), Cell::share(0, 0)],
            ..Row::default()
        });
    }
    let cols = ["stats_col_wrote", "stats_col_first", "stats_col_reply_time", "stats_col_in_work", "stats_col_notes"];
    let mut by_person = table("people", w, "stats_team_people", "stats_col_who", &cols, rows, "full");
    by_person.hint = w.get("stats_team_hint");
    out.push(Block::Table(by_person));

    let rows = boxes
        .iter()
        .map(|(id, email)| {
            let here: Vec<&crate::store::analytics::Request> = asks.iter().filter(|ask| ask.account_id == *id).collect();
            let done: Vec<i64> = here.iter().filter_map(|ask| ask.wait).collect();
            Row {
                name: email.clone(),
                href: format!("/mail?box_id={id}"),
                cells: vec![Cell::count(here.len() as i64, w), Cell::share(done.len() as i64, here.len() as i64), Cell::time(math::median(&done), w)],
                ..Row::default()
            }
        })
        .collect();
    let cols = ["stats_requests", "stats_replied", "stats_col_reply_time"];
    out.push(Block::Table(table("boxes", w, "stats_team_boxes", "stats_col_box", &cols, rows, "full").with_bars()));

    Ok(out)
}

// ── Outreach ────────────────────────────────────────────────────────────

/// How the assistant sorts replies, in the order we show them:
/// from what we wrote for, to noise.
const REPLIES: [&str; 8] = ["interested", "question", "later", "declined", "wrong_person", "unsubscribe", "auto", "other"];

/// Which columns make sense to show: where opens and clicks were not
/// counted in any campaign, a column of dashes only gets in the way.
struct Cut {
    opens: bool,
    clicks: bool,
}

impl Cut {
    fn cols(&self) -> Vec<&'static str> {
        let mut cols = vec!["stats_col_sent", "stats_col_bounced"];
        if self.opens {
            cols.push("stats_col_opened");
        }
        if self.clicks {
            cols.push("stats_col_clicked");
        }
        cols.push("stats_col_answered");
        cols
    }

    fn cells(&self, tally: &Tally, w: &Words) -> Vec<Cell> {
        let mut cells = vec![Cell::count(tally.sent, w), Cell::share(tally.bounced, tally.sent)];
        if self.opens {
            cells.push(Cell::share(tally.opened, tally.seen));
        }
        if self.clicks {
            cells.push(Cell::share(tally.clicked, tally.linked));
        }
        // Replies come from people the email reached, not from emails.
        cells.push(Cell::share(tally.answered, tally.reached));
        cells
    }

    fn row(&self, name: String, tally: &Tally, w: &Words) -> Row {
        Row { name, cells: self.cells(tally, w), ..Row::default() }
    }
}

fn outreach(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    let campaigns = store.campaign_names(user_id)?;
    // There are no campaigns and never were. If there were, their emails stayed in the log, and there is something to count.
    if campaigns.is_empty() && !store.outreach_any(user_id)? {
        return Ok(note("none", w, "outreach_none", "stats_outreach_none_hint", "/outreach", "outreach_title"));
    }
    let name_of: HashMap<i64, &str> = campaigns.iter().map(|campaign| (campaign.id, campaign.name.as_str())).collect();
    // Deleted campaigns go in one row: their emails can no longer be told apart.
    let campaign = |id: i64| name_of.get(&id).map(|name| name.to_string()).unwrap_or_else(|| w.get("stats_campaign_gone"));

    let sends = store.outreach_sends(user_id, f.span)?;
    let all = math::total(&sends);
    let old = math::total(&store.outreach_sends(user_id, f.before)?);
    let replies = store.outreach_replies(user_id, f.span)?;
    let replies_was = store.outreach_replies(user_id, f.before)?;
    let (agreed, placed) = store.outreach_wins(user_id, f.span)?;
    let (agreed_was, placed_was) = store.outreach_wins(user_id, f.before)?;
    let waits: Vec<i64> = replies.iter().filter_map(|reply| reply.wait).collect();
    let waits_was: Vec<i64> = replies_was.iter().filter_map(|reply| reply.wait).collect();
    let cut = Cut { opens: all.seen > 0, clicks: all.linked > 0 };
    let shift = f.span.shift;

    let mut tiles = vec![
        Tile::count("sent", w.get("stats_sent"), all.sent, old.sent, w),
        Tile::share("delivered", w.get("stats_delivered"), (all.delivered(), all.sent), (old.delivered(), old.sent), w),
        Tile::share("opened", w.get("stats_opened"), (all.opened, all.seen), (old.opened, old.seen), w),
        Tile::share("clicked", w.get("stats_clicked"), (all.clicked, all.linked), (old.clicked, old.linked), w),
        Tile::share("answered", w.get("stats_answered"), (all.answered, all.reached), (old.answered, old.reached), w),
        Tile::count("positive", w.get("stats_positive"), all.positive, old.positive, w),
        Tile::count("agreed", w.get("stats_agreed"), agreed, agreed_was, w),
    ];
    // There are always eight tiles: they stand in even rows. The last one is the links
    // in place where campaigns are about links, and the reply time where they are not.
    tiles.push(if campaigns.iter().any(|campaign| campaign.kind == "links") {
        Tile::count("placed", w.get("stats_placed"), placed, placed_was, w)
    } else {
        Tile::time("reply_wait", w.get("stats_reply_wait"), math::median(&waits), math::median(&waits_was), w)
    });
    let mut out = vec![Block::Tiles(Tiles { key: "total", title: f.title.clone(), tiles })];

    let flow = [
        serie(w, "stats_sent", "base", f, &by_day(sends.iter().map(|send| send.sent_at), shift)),
        serie(w, "stats_answers", "mark", f, &by_day(replies.iter().map(|reply| reply.reply_at), shift)),
    ];
    out.push(Block::Chart(math::chart("flow", w.get("stats_outreach_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w).at("wide")));

    // What people reply: by how the assistant sorted the reply.
    let mut kinds: BTreeMap<&str, i64> = BTreeMap::new();
    for reply in &replies {
        *kinds.entry(REPLIES.iter().copied().find(|kind| *kind == reply.kind).unwrap_or("")).or_default() += 1;
    }
    let total = replies.len() as i64;
    let mut rows: Vec<Row> = REPLIES
        .iter()
        .filter_map(|kind| kinds.get(kind).map(|count| part_row(w.get(&format!("outreach_reply_{kind}")), *count, total, w)))
        .collect();
    if let Some(count) = kinds.get("") {
        rows.push(part_row(w.get("stats_reply_unsorted"), *count, total, w));
    }
    let mut answers = table("replies", w, "stats_replies", "stats_col_reply", &["stats_col_count", "stats_col_share"], rows, "side").with_bars();
    // How soon people reply: half of the replies come faster than this.
    if let Some(wait) = math::median(&waits) {
        answers.hint = w.get("stats_replies_hint").replace("{time}", &math::span_words(wait, w.dict));
    }
    out.push(Block::Table(answers));

    // Campaigns: the one with more emails is higher; deleted ones in the last row.
    let mut by_campaign: Vec<(i64, Tally)> = math::tally(&sends, |send| send.campaign_id).into_iter().collect();
    by_campaign.sort_by(|a, b| (a.0 == 0).cmp(&(b.0 == 0)).then(b.1.sent.cmp(&a.1.sent)).then(a.0.cmp(&b.0)));
    let rows = by_campaign
        .iter()
        .map(|(id, tally)| Row { href: if *id == 0 { String::new() } else { format!("/outreach?id={id}") }, ..cut.row(campaign(*id), tally, w) })
        .collect();
    out.push(Block::Table(table("campaigns", w, "stats_campaigns", "stats_col_campaign", &cut.cols(), rows, "full")));

    // Deals: what is in progress now and how it ended over the period, for campaigns
    // that run a funnel or at least agreed on something. Amounts are in
    // the campaign's currency: roubles and dollars do not add up in one row.
    let deals = store.outreach_deals(user_id, f.span)?;
    let stages = store.outreach_stages(user_id)?;
    let money = |value: i64, currency: &str| Cell {
        text: if currency.is_empty() || value == 0 { w.num(value) } else { format!("{}\u{a0}{currency}", w.num(value)) },
        raw: value.to_string(),
        quiet: value == 0,
    };
    let rows: Vec<Row> = campaigns
        .iter()
        .filter_map(|c| {
            let last = c.stages.len() as i64;
            let open: Vec<_> = stages.iter().filter(|stage| stage.campaign_id == c.id && stage.stage < last).collect();
            let closed: Vec<_> = deals.iter().filter(|deal| deal.campaign_id == c.id).collect();
            if open.is_empty() && closed.is_empty() {
                return None;
            }
            let won: Vec<_> = closed.iter().filter(|deal| deal.won).collect();
            Some(Row {
                name: c.name.clone(),
                href: format!("/outreach?id={}", c.id),
                cells: vec![
                    Cell::count(open.iter().map(|stage| stage.count).sum(), w),
                    money(open.iter().map(|stage| stage.sum).sum(), &c.currency),
                    Cell::count(won.len() as i64, w),
                    money(won.iter().map(|deal| deal.value).sum(), &c.currency),
                    Cell::count((closed.len() - won.len()) as i64, w),
                ],
                ..Row::default()
            })
        })
        .collect();
    if !rows.is_empty() {
        let cols = ["stats_col_in_work", "stats_col_open_sum", "stats_col_won", "stats_col_revenue", "stats_col_lost"];
        let mut table = table("deals", w, "stats_deals", "stats_col_campaign", &cols, rows, "full");
        table.hint = w.get("stats_deals_hint");
        out.push(Block::Table(table));
    }

    // Funnels by stage: who stands where right now.
    let rows: Vec<Row> = campaigns
        .iter()
        .filter(|c| stages.iter().any(|stage| stage.campaign_id == c.id))
        .flat_map(|c| {
            let stages = &stages;
            let money = &money;
            c.stages.iter().enumerate().map(move |(index, name)| {
                let here = stages.iter().find(|stage| stage.campaign_id == c.id && stage.stage == index as i64 + 1);
                Row {
                    name: name.clone(),
                    note: c.name.clone(),
                    href: format!("/outreach?id={}&show=stage{}", c.id, index + 1),
                    cells: vec![Cell::count(here.map(|stage| stage.count).unwrap_or(0), w), money(here.map(|stage| stage.sum).unwrap_or(0), &c.currency)],
                    ..Row::default()
                }
            })
        })
        .collect();
    if !rows.is_empty() {
        out.push(Block::Table(table("stages", w, "stats_stages", "stats_col_stage", &["stats_col_now", "stats_col_open_sum"], rows, "full").with_bars()));
    }

    // Which chain email works, across all campaigns at once.
    let letter = w.get("stats_letter");
    // The comeback email (step zero) goes as a word and in the last row: it does not stand in
    // the chain's order.
    let back = w.get("report_step_back");
    let step_name = |step: i64| if step == 0 { back.clone() } else { format!("{letter} {step}") };
    let by_step = math::tally(&sends, |send| send.step);
    let rows = by_step
        .iter()
        .filter(|(step, _)| **step != 0)
        .chain(by_step.iter().filter(|(step, _)| **step == 0))
        .map(|(step, tally)| cut.row(step_name(*step), tally, w))
        .collect();
    let mut steps = table("steps", w, "stats_steps", "stats_col_step", &cut.cols(), rows, "half");
    steps.hint = w.get("stats_steps_hint");
    out.push(Block::Table(steps));

    let lost = store.outreach_lost(user_id, f.span)?;
    let whole: i64 = lost.iter().map(|(_, count)| count).sum();
    let rows = lost
        .iter()
        .map(|(why, count)| part_row(w.dict.get(&format!("outreach_why_{why}")).cloned().unwrap_or_else(|| why.clone()), *count, whole, w))
        .collect();
    out.push(Block::Table(table("lost", w, "stats_lost", "stats_col_why", &["stats_col_count", "stats_col_share"], rows, "half").with_bars()));

    // Subjects as written in the campaign: in the email log the subject is already
    // substituted, and each recipient has their own.
    let mut subject_of: HashMap<(i64, i64, i64), String> = HashMap::new();
    for step in store.campaign_subjects(user_id)? {
        let second = if step.subject_b.trim().is_empty() { step.subject.clone() } else { step.subject_b.clone() };
        subject_of.insert((step.campaign_id, step.step, 0), step.subject);
        subject_of.insert((step.campaign_id, step.step, 1), second);
    }
    let mut by_subject: Vec<(String, Tally)> = math::tally(&sends, |send| subject_of.get(&(send.campaign_id, send.step, send.variant)).map(|subject| subject.trim().to_string()).unwrap_or_default())
        .into_iter()
        // An email without its own subject continues the first one's conversation ("Re: …"): it has no subject.
        .filter(|(subject, _)| !subject.is_empty())
        .collect();
    by_subject.sort_by(|a, b| b.1.answered.cmp(&a.1.answered).then(b.1.sent.cmp(&a.1.sent)).then(a.0.cmp(&b.0)));
    let rows = by_subject.iter().take(TOP as usize).map(|(subject, tally)| cut.row(subject.clone(), tally, w)).collect();
    let mut subjects = table("subjects", w, "stats_subjects", "stats_col_subject", &cut.cols(), rows, "full");
    subjects.hint = w.get("stats_subjects_hint");
    out.push(Block::Table(subjects));

    // Email versions: only where both left during the period.
    let by_variant = math::tally(&sends, |send| (send.campaign_id, send.step, send.variant));
    let both: BTreeSet<(i64, i64)> = by_variant
        .keys()
        // Deleted campaigns' emails can no longer be told apart: each of them had its own "email 1".
        .filter(|(campaign_id, step, variant)| *campaign_id != 0 && *variant == 0 && by_variant.contains_key(&(*campaign_id, *step, 1)))
        .map(|(campaign_id, step, _)| (*campaign_id, *step))
        .collect();
    if !both.is_empty() {
        let rows = by_variant
            .iter()
            .filter(|((campaign_id, step, _), _)| both.contains(&(*campaign_id, *step)))
            .map(|((campaign_id, step, variant), tally)| {
                let side = w.get(if *variant == 0 { "stats_variant_a" } else { "stats_variant_b" });
                Row { note: campaign(*campaign_id), ..cut.row(format!("{} · {side}", step_name(*step)), tally, w) }
            })
            .collect();
        out.push(Block::Table(table("variants", w, "stats_variants", "stats_col_variant", &cut.cols(), rows, "full")));
    }

    let boxes: HashMap<i64, String> = store.list_accounts(user_id)?.into_iter().map(|account| (account.id, account.email)).collect();
    let rows = math::tally(&sends, |send| send.account_id)
        .iter()
        .map(|(id, tally)| cut.row(boxes.get(id).cloned().unwrap_or_else(|| w.get("api_box_gone")), tally, w))
        .collect();
    out.push(Block::Table(table("senders", w, "stats_out_boxes", "stats_col_box", &cut.cols(), rows, "half")));

    let by_service = math::tally(&sends, |send| math::service_of(&send.to_addr));
    let rows = math::SERVICES
        .iter()
        .filter_map(|service| by_service.get(service).map(|tally| cut.row(w.get(&format!("stats_service_{service}")), tally, w)))
        .collect();
    out.push(Block::Table(table("services", w, "stats_services", "stats_col_service", &cut.cols(), rows, "half")));

    // The weekday and hour are in the person's local time: that is how they chose them.
    let weekdays = i18n::split_names(w.dict, "weekdays_short");
    let rows = math::tally(&sends, |send| ((send.sent_at + shift).div_euclid(86_400) + 3).rem_euclid(7))
        .iter()
        .map(|(day, tally)| cut.row(weekdays.get(*day as usize).cloned().unwrap_or_default(), tally, w))
        .collect();
    out.push(Block::Table(table("weekdays", w, "stats_weekdays", "stats_col_day", &cut.cols(), rows, "half")));

    // Hours as a chart: twenty-four rows of a table are no longer an overview. Next to
    // the sent ones, replies to that hour's emails: one sees when we write and what gets replies.
    let by_hour = math::tally(&sends, |send| (send.sent_at + shift).rem_euclid(86_400) / 3600);
    let hourly = |pick: fn(&Tally) -> i64| (0..24).map(|hour| by_hour.get(&hour).map(pick).unwrap_or(0)).collect::<Vec<_>>();
    let hours = [
        Series { label: w.get("stats_sent"), tone: "base", values: hourly(|tally| tally.sent) },
        Series { label: w.get("stats_answers"), tone: "mark", values: hourly(|tally| tally.answered) },
    ];
    out.push(Block::Chart(math::chart("hours", w.get("stats_send_hours"), &hour_marks(), &hours, Mode::Side, Ticks::Every(6), w).at("half")));

    Ok(out)
}

// ── Mailings ────────────────────────────────────────────────────────────

fn mailings(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    if store.lists_count(user_id)? == 0 {
        return Ok(note("none", w, "mailing_none", "stats_mailings_none_hint", "/mailings", "mailing_title"));
    }
    let now = store.mailing_counts(user_id, f.span)?;
    let was = store.mailing_counts(user_id, f.before)?;
    let sleeping = store.sleeping_subscribers(user_id, chrono::Utc::now().timestamp(), SLEEP_DAYS * 86_400)?;

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            // How many are subscribed: a number for now: there was none in the previous
            // period. Of them dormant: those who have not opened a single email for long.
            Tile::plain("active", w.get("stats_subscribed"), now.active, w).noted(if sleeping > 0 {
                w.get("stats_sleeping_note").replace("{count}", &w.num(sleeping)).replace("{n}", &SLEEP_DAYS.to_string())
            } else {
                String::new()
            }),
            Tile::count("joined", w.get("stats_joined"), now.joined, was.joined, w),
            Tile::count("gone", w.get("stats_gone"), now.gone, was.gone, w),
            Tile::count("sent", w.get("stats_sent"), now.sent, was.sent, w),
            Tile::share("opened", w.get("stats_opened"), (now.opened, now.seen), (was.opened, was.seen), w),
            Tile::share("clicked", w.get("stats_clicked"), (now.clicked, now.linked), (was.clicked, was.linked), w),
            Tile::share("left", w.get("stats_left"), (now.left, now.sent - now.bounced), (was.left, was.sent - was.bounced), w),
            Tile::count("complained", w.get("stats_complained"), now.complained, was.complained, w),
        ],
    })];

    let (joined, gone) = store.subscribers_flow(user_id, f.span)?;
    let base = [serie(w, "stats_joined", "mark", f, &joined), serie(w, "stats_gone", "base", f, &gone)];
    out.push(Block::Chart(math::chart("base", w.get("stats_base"), &f.marks, &base, Mode::Side, Ticks::Auto, w).at("wide")));

    let sources = store.subscriber_sources(user_id, f.span)?;
    let whole: i64 = sources.iter().map(|(_, count)| count).sum();
    let rows = sources
        .iter()
        .map(|(source, count)| part_row(w.dict.get(&format!("stats_source_{source}")).cloned().unwrap_or_else(|| source.clone()), *count, whole, w))
        .collect();
    out.push(Block::Table(table("sources", w, "stats_sources", "stats_col_source", &["stats_col_count", "stats_col_share"], rows, "side").with_bars()));

    let (sent, opened, clicked) = store.mailing_flow(user_id, f.span)?;
    let letters = [serie(w, "stats_sent", "base", f, &sent), serie(w, "stats_opened", "mark", f, &opened), serie(w, "stats_clicked", "ink", f, &clicked)];
    out.push(Block::Chart(math::chart("letters", w.get("stats_issue_flow"), &f.marks, &letters, Mode::Side, Ticks::Auto, w)));

    let rows = store
        .mailing_issues(user_id, f.span, 20)?
        .into_iter()
        .map(|issue| {
            let delivered = issue.sent - issue.bounced;
            // Where an issue did not count opens: a dash, not "zero opened".
            let rate = |counted: bool, part: i64| if counted { Cell::share(part, delivered) } else { Cell::share(0, 0) };
            Row {
                name: if issue.subject.trim().is_empty() { w.get("no_subject") } else { issue.subject },
                note: issue.list,
                href: format!("/mailings/issue?id={}", issue.id),
                cells: vec![
                    Cell::count(issue.sent, w),
                    rate(issue.track_opens, issue.opened),
                    rate(issue.track_clicks, issue.clicked),
                    Cell::count(issue.left, w),
                    Cell::count(issue.complained, w),
                ],
                ..Row::default()
            }
        })
        .collect();
    let cols = ["stats_col_sent", "stats_col_opened", "stats_col_clicked", "stats_col_left", "stats_col_complained"];
    out.push(Block::Table(table("issues", w, "stats_issues", "stats_col_issue", &cols, rows, "full")));

    let rows = store.mailing_links(user_id, f.span, 15)?.into_iter().map(|(url, count)| Row { name: url, cells: vec![Cell::count(count, w)], ..Row::default() }).collect();
    out.push(Block::Table(table("links", w, "stats_links", "stats_col_link", &["stats_col_clicks"], rows, "full").with_bars()));

    Ok(out)
}

// ── Deliverability ──────────────────────────────────────────────────────

fn delivery(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    let (sent, bounced, complained) = store.bulk_flow(user_id, f.span)?;
    let (sent_was, bounced_was, complained_was) = store.bulk_flow(user_id, f.before)?;
    let probes = store.probes_by_day(user_id, f.span)?;
    let probes_was = store.probes_by_day(user_id, f.before)?;
    let (passed, failed) = store.dmarc_by_day(user_id, f.span)?;
    let (passed_was, failed_was) = store.dmarc_by_day(user_id, f.before)?;
    let (warm, warm_spam) = store.warmup_spam(user_id, f.span)?;
    let (warm_was, warm_spam_was) = store.warmup_spam(user_id, f.before)?;

    // The delivery check: how many emails landed in the inbox out of all whose fate is known.
    let landed = |days: &[crate::store::analytics::ProbeDay]| {
        let inbox: i64 = days.iter().map(|day| day.inbox).sum();
        (inbox, inbox + days.iter().map(|day| day.spam + day.other).sum::<i64>())
    };
    if sum(&sent) + sum(&sent_was) + landed(&probes).1 + sum(&passed) + sum(&failed) + warm == 0 {
        return Ok(note("none", w, "stats_delivery_none", "stats_delivery_none_hint", "/delivery", "delivery_title"));
    }

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            Tile::count("sent", w.get("stats_bulk"), sum(&sent), sum(&sent_was), w),
            Tile::share("bounced", w.get("stats_bounce_rate"), (sum(&bounced), sum(&sent)), (sum(&bounced_was), sum(&sent_was)), w),
            Tile::count("complained", w.get("stats_complained"), sum(&complained), sum(&complained_was), w),
            Tile::share("inbox", w.get("stats_inbox"), landed(&probes), landed(&probes_was), w),
            Tile::share("dmarc", w.get("stats_dmarc"), (sum(&passed), sum(&passed) + sum(&failed)), (sum(&passed_was), sum(&passed_was) + sum(&failed_was)), w),
            Tile::share("warm_spam", w.get("stats_warm_spam"), (warm_spam, warm), (warm_spam_was, warm_was), w),
        ],
    })];

    let flow = [serie(w, "stats_bulk", "base", f, &sent)];
    out.push(Block::Chart(math::chart("sent", w.get("stats_bulk_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w).at("half")));
    let back = [serie(w, "stats_col_bounced", "bad", f, &bounced), serie(w, "stats_complained", "ink", f, &complained)];
    out.push(Block::Chart(math::chart("bounces", w.get("stats_bounces"), &f.marks, &back, Mode::Side, Ticks::Auto, w).at("half")));

    let part = |pick: fn(&crate::store::analytics::ProbeDay) -> i64| -> ByDay { probes.iter().map(|day| (day.day, pick(day))).collect() };
    let fates = [
        serie(w, "stats_probe_inbox", "mark", f, &part(|day| day.inbox)),
        serie(w, "stats_probe_other", "base", f, &part(|day| day.other)),
        serie(w, "stats_probe_spam", "bad", f, &part(|day| day.spam)),
    ];
    out.push(Block::Chart(math::chart("probes", w.get("stats_probes"), &f.marks, &fates, Mode::Stack, Ticks::Auto, w).at("half")));
    let dmarc = [serie(w, "stats_dmarc_pass", "base", f, &passed), serie(w, "stats_dmarc_fail", "bad", f, &failed)];
    out.push(Block::Chart(math::chart("dmarc", w.get("stats_dmarc_flow"), &f.marks, &dmarc, Mode::Stack, Ticks::Auto, w).at("half")));

    // Recipient services: Gmail accepts an email while Outlook bounces the same one.
    let mut by_service: BTreeMap<&str, (i64, i64, i64)> = BTreeMap::new();
    for (domain, sent, bounced, complained) in store.bulk_domains(user_id, f.span)? {
        let entry = by_service.entry(math::service_of(&domain)).or_default();
        *entry = (entry.0 + sent, entry.1 + bounced, entry.2 + complained);
    }
    let rows = math::SERVICES
        .iter()
        .filter_map(|service| {
            by_service.get(service).map(|(sent, bounced, complained)| Row {
                name: w.get(&format!("stats_service_{service}")),
                cells: vec![Cell::count(*sent, w), Cell::share(*bounced, *sent), Cell::count(*complained, w)],
                ..Row::default()
            })
        })
        .collect();
    let cols = ["stats_col_sent", "stats_col_bounced", "stats_col_complained"];
    out.push(Block::Table(table("services", w, "stats_services_out", "stats_col_service", &cols, rows, "full").with_bars()));

    Ok(out)
}

// ── Site emails ─────────────────────────────────────────────────────────

fn sites(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    let keys = store.site_keys(user_id, f.span)?;
    let keys_was = store.site_keys(user_id, f.before)?;
    if keys.is_empty() && keys_was.is_empty() && store.site_keys_count(user_id)? == 0 {
        return Ok(note("none", w, "api_none", "stats_sites_none_hint", "/settings#api", "api_title"));
    }
    let total = |keys: &[crate::store::analytics::KeyFlow], pick: fn(&crate::store::analytics::KeyFlow) -> i64| keys.iter().map(pick).sum::<i64>();

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            Tile::count("asked", w.get("stats_asked"), total(&keys, |key| key.asked), total(&keys_was, |key| key.asked), w),
            Tile::count("sent", w.get("stats_site_sent"), total(&keys, |key| key.sent), total(&keys_was, |key| key.sent), w),
            Tile::count("failed", w.get("stats_site_failed"), total(&keys, |key| key.failed), total(&keys_was, |key| key.failed), w),
            Tile::share(
                "bounced",
                w.get("stats_bounce_rate"),
                (total(&keys, |key| key.bounced), total(&keys, |key| key.sent)),
                (total(&keys_was, |key| key.bounced), total(&keys_was, |key| key.sent)),
                w,
            ),
        ],
    })];

    let (asked, bounced) = store.site_flow(user_id, f.span)?;
    let flow = [serie(w, "stats_asked", "base", f, &asked), serie(w, "stats_col_bounced", "bad", f, &bounced)];
    out.push(Block::Chart(math::chart("flow", w.get("stats_site_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w)));

    let rows = keys
        .iter()
        .map(|key| Row {
            // A revoked key no longer carries a name, but its emails remain.
            name: if key.name.trim().is_empty() { w.get("stats_key_gone") } else { key.name.clone() },
            cells: vec![Cell::count(key.asked, w), Cell::count(key.sent, w), Cell::count(key.failed, w), Cell::share(key.bounced, key.sent)],
            ..Row::default()
        })
        .collect();
    let cols = ["stats_col_asked", "stats_col_sent", "stats_col_failed", "stats_col_bounced"];
    out.push(Block::Table(table("keys", w, "stats_keys", "stats_col_key", &cols, rows, "full").with_bars()));

    Ok(out)
}

// ── Assistant ───────────────────────────────────────────────────────────

fn assist(store: &Store, user_id: i64, f: &Frame, w: &Words) -> anyhow::Result<Vec<Block>> {
    if !store.assistant_ready(user_id) && !store.assist_any(user_id)? {
        return Ok(note("none", w, "stats_assist_none", "stats_assist_none_hint", "/settings#assistant", "assist_title"));
    }
    let total = |span: Span| store.assist_use(user_id, span, None).map(|rows| rows.into_iter().next().unwrap_or_default());
    let (now, was) = (total(f.span)?, total(f.before)?);

    let mut out = vec![Block::Tiles(Tiles {
        key: "total",
        title: f.title.clone(),
        tiles: vec![
            Tile::count("calls", w.get("stats_calls"), now.calls, was.calls, w),
            Tile::count("tokens_in", w.get("stats_tokens_in"), now.tokens_in, was.tokens_in, w),
            Tile::count("tokens_out", w.get("stats_tokens_out"), now.tokens_out, was.tokens_out, w),
            Tile::count("failed", w.get("stats_refused"), now.failed, was.failed, w),
        ],
    })];

    let (calls, failed) = store.assist_flow(user_id, f.span)?;
    let flow = [serie(w, "stats_calls_flow", "base", f, &calls), serie(w, "stats_refused_flow", "bad", f, &failed)];
    out.push(Block::Chart(math::chart("flow", w.get("stats_assist_flow"), &f.marks, &flow, Mode::Side, Ticks::Auto, w)));

    // What it is spent on: the task is named in words; an unknown one as recorded.
    let rows = store
        .assist_use(user_id, f.span, Some("what"))?
        .into_iter()
        .map(|used| Row {
            name: if crate::assist::TASKS.contains(&used.name.as_str()) { w.get(&format!("stats_what_{}", used.name)) } else { used.name },
            cells: vec![Cell::count(used.calls, w), Cell::count(used.tokens_in, w), Cell::count(used.tokens_out, w), Cell::count(used.failed, w)],
            ..Row::default()
        })
        .collect();
    let cols = ["stats_col_calls", "stats_col_tokens_in", "stats_col_tokens_out", "stats_col_refused"];
    let mut whats = table("whats", w, "stats_assist_whats", "stats_col_task", &cols, rows, "wide").with_bars();
    whats.hint = w.get("stats_assist_hint");
    out.push(Block::Table(whats));

    let rows = store
        .assist_use(user_id, f.span, Some("model"))?
        .into_iter()
        .map(|used| Row { name: used.name, cells: vec![Cell::count(used.calls, w), Cell::count(used.tokens_in + used.tokens_out, w)], ..Row::default() })
        .collect();
    out.push(Block::Table(table("models", w, "stats_assist_models", "stats_col_model", &["stats_col_calls", "stats_col_tokens"], rows, "side").with_bars()));

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::Chart;

    #[test]
    fn every_assistant_task_and_every_tab_has_a_word() {
        for (locale, _) in crate::i18n::available() {
            let dict = i18n::dictionary(locale);
            for task in crate::assist::TASKS {
                assert!(dict.get(&format!("stats_what_{task}")).is_some_and(|word| !word.is_empty()), "{locale}: stats_what_{task}");
            }
            for tab in TABS {
                assert!(dict.get(&format!("stats_tab_{tab}")).is_some_and(|word| !word.is_empty()), "{locale}: stats_tab_{tab}");
            }
            for service in math::SERVICES {
                assert!(dict.get(&format!("stats_service_{service}")).is_some_and(|word| !word.is_empty()), "{locale}: stats_service_{service}");
            }
        }
    }

    fn words(dict: &crate::when::Dict) -> Words<'_> {
        Words { dict, locale: "ru" }
    }

    #[test]
    fn the_tab_and_period_are_taken_only_from_their_lists() {
        let ask = |tab: &str, days: Option<i64>| Ask { tab: tab.into(), days, ..Ask::default() };
        assert_eq!((ask("", None).tab(), ask("", None).days()), ("mail", 30));
        assert_eq!(ask("team", Some(7)).tab(), "team");
        assert_eq!((ask("outreach", Some(90)).tab(), ask("outreach", Some(90)).days()), ("outreach", 90));
        // A foreign word and a foreign number give the default, not an error.
        assert_eq!((ask("../admin", Some(31)).tab(), ask("x", Some(31)).days()), ("mail", 30));
        assert_eq!(ask("sites", Some(-7)).days(), 30);
    }

    #[test]
    fn the_export_repeats_the_screen_numbers_and_does_not_execute() {
        let dict: crate::when::Dict = [("stats_of", "of"), ("stats_pp", "pp"), ("stats_peak", "Peak")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let w = words(&dict);
        let chart: Chart = math::chart(
            "flow",
            "Flow".into(),
            &[Mark::plain("Oct 10".into(), "2026-10-10".into()), Mark::plain("Oct 11".into(), "2026-10-11".into())],
            &[Series { label: "Received".into(), tone: "base", values: vec![3, 1200] }, Series { label: "Written".into(), tone: "mark", values: vec![0, 2] }],
            Mode::Side,
            Ticks::Auto,
            &w,
        );
        let blocks = vec![
            Block::Tiles(Tiles {
                key: "total",
                title: "Last 30 days".into(),
                tiles: vec![Tile::count("came", "Received".into(), 1203, 800, &w), Tile::share("opened", "Opened".into(), (0, 0), (0, 0), &w)],
            }),
            Block::Chart(chart),
            Block::Table(Table {
                title: "Who writes".into(),
                cols: vec!["Emails".into(), "Share".into()],
                rows: vec![Row { name: "=cmd|' /C calc'!A0".into(), cells: vec![Cell::count(1200, &w), Cell::share(1200, 1203)], ..Row::default() }],
                ..Table::default()
            }),
            Block::Note(Note::default()),
        ];
        let csv = to_csv(&blocks);
        let lines: Vec<&str> = csv.trim_start_matches('\u{feff}').split("\r\n").collect();
        assert_eq!(
            lines,
            vec![
                "section,row,metric,value",
                // A number without thousands separators: a program reads the file.
                "Last 30 days,Received,value,1203",
                "Last 30 days,Received,before,800",
                // A dash on screen is an empty field, not a zero.
                "Last 30 days,Opened,value,",
                "Flow,2026-10-10,Received,3",
                "Flow,2026-10-10,Written,0",
                "Flow,2026-10-11,Received,1200",
                "Flow,2026-10-11,Written,2",
                // A foreign name that looks like a formula does not become a formula.
                "Who writes,'=cmd|' /C calc'!A0,Emails,1200",
                "Who writes,'=cmd|' /C calc'!A0,Share,100",
                "",
            ]
        );
    }
}
