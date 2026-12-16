// SPDX-License-Identifier: AGPL-3.0-only
//! Tasks: the to-do list, recording them from an email and the "done" mark.
//!
//! An email that needs something done becomes a task in one
//! click, and stops taking up space in the head and in the inbox. The task
//! remembers the email and leads back to it; the email shows what was
//! promised on it and whether it is done.
//!
//! The list is laid out by due date: overdue, today, tomorrow,
//! the rest with a due date, and what has none. Done items go down and
//! do not get in the way, but stay until removed: "what did I do this
//! week" is a question too.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use chrono::TimeZone as _;
use serde::Deserialize;

use super::undo::Revert;
use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale};
use crate::i18n;
use crate::store::tasks::Task;
use crate::when::Local;

/// How many done tasks we show: the latest; the rest are for cleanup.
const DONE_SHOWN: i64 = 50;

/// How many open tasks we read per page: all there can be.
const OPEN_SHOWN: i64 = crate::store::tasks::OPEN_MAX;

#[derive(Deserialize, Default)]
pub struct TasksQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// Which task to show expanded: the one just edited or
    /// the one reached from an email.
    #[serde(default, deserialize_with = "super::maybe")]
    pub open: Option<i64>,
    /// The result of the last action, as a dictionary key, not words: the screen does not
    /// repeat words from the address, otherwise someone else's link would speak to
    /// the person in our voice.
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// The undo key: removed tasks can still be brought back.
    #[serde(default)]
    pub undo: Option<String>,
    #[serde(default)]
    pub undone: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<TasksQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: query.lang.clone() });
    let ctx = page_context(locale, &jar);
    match build(&state, &user, &ctx, &query) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

/// Where a task goes in the list: by its due date relative to "now".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Late,
    Today,
    Tomorrow,
    Later,
    Free,
}

impl Part {
    pub const ALL: [Part; 5] = [Part::Late, Part::Today, Part::Tomorrow, Part::Later, Part::Free];

    pub fn key(self) -> &'static str {
        match self {
            Self::Late => "late",
            Self::Today => "today",
            Self::Tomorrow => "tomorrow",
            Self::Later => "later",
            Self::Free => "free",
        }
    }
}

/// The person's day boundaries: the start of tomorrow and of the day after.
pub fn day_edges(now: i64) -> (i64, i64) {
    let today = Local.timestamp_opt(now, 0).single().map(|moment| moment.date_naive()).unwrap_or_default();
    let start = |days: i64| {
        (today + chrono::Duration::days(days))
            .and_hms_opt(0, 0, 0)
            .and_then(|naive| Local.from_local_datetime(&naive).earliest())
            .map(|moment| moment.timestamp())
            .unwrap_or(now + days * 86400)
    };
    (start(1), start(2))
}

/// Which part of the list a task goes to. Overdue means the due date has passed;
/// "today" means before the end of the person's current day.
pub fn part_of(due_at: Option<i64>, now: i64, edges: (i64, i64)) -> Part {
    match due_at {
        None => Part::Free,
        Some(due) if due < now => Part::Late,
        Some(due) if due < edges.0 => Part::Today,
        Some(due) if due < edges.1 => Part::Tomorrow,
        Some(_) => Part::Later,
    }
}

/// The due date in the form the date picker understands: the person's local time.
pub fn picked(due_at: Option<i64>) -> String {
    due_at
        .and_then(|at| Local.timestamp_opt(at, 0).single())
        .map(|moment| moment.format("%Y-%m-%dT%H:%M").to_string())
        .unwrap_or_default()
}

/// The due date from the date picker. Empty means no due date; something unclear also means no due date:
/// the task matters more than the field where a mistake was made.
pub fn parse_due(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let naive = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M")
        .ok()
        .or_else(|| chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok().and_then(|day| day.and_hms_opt(18, 0, 0)))?;
    Local.from_local_datetime(&naive).earliest().map(|moment| moment.timestamp())
}

/// A task for the screen.
pub fn view(task: &Task, now: i64, dict: &crate::when::Dict, open: bool) -> minijinja::Value {
    minijinja::context! {
        id => task.id,
        title => task.title.clone(),
        notes => task.notes.clone(),
        due => task.due_at.map(|at| crate::when::soon(at, dict)).unwrap_or_default(),
        due_value => picked(task.due_at),
        late => !task.done() && task.due_at.is_some_and(|at| at < now),
        done => task.done(),
        done_when => task.done_at.map(|at| crate::when::brief(at, dict)).unwrap_or_default(),
        // The email the task came from: a link while it exists; otherwise words.
        subject => task.subject.clone(),
        sender => task.sender.clone(),
        link => task.message_id.map(|id| format!("/mail?id={id}")).unwrap_or_default(),
        // A task from a campaign leads to its recipient, while they exist.
        lead_link => task
            .campaign_id
            .map(|campaign| format!("/outreach?id={campaign}&q={}#prospects", super::urlencode(&task.prospect_email)))
            .unwrap_or_default(),
        from_letter => !task.anchor.is_empty() || !task.subject.is_empty(),
        open => open,
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    query: &TasksQuery,
) -> anyhow::Result<String> {
    let dict = &ctx.dict;
    let now = chrono::Utc::now().timestamp();
    let edges = day_edges(now);

    let open = state.store.tasks(user.id, false, OPEN_SHOWN)?;
    let done = state.store.tasks(user.id, true, DONE_SHOWN)?;
    let parts: Vec<minijinja::Value> = Part::ALL
        .iter()
        .filter_map(|part| {
            let rows: Vec<minijinja::Value> = open
                .iter()
                .filter(|task| part_of(task.due_at, now, edges) == *part)
                .map(|task| view(task, now, dict, query.open == Some(task.id)))
                .collect();
            (!rows.is_empty()).then(|| {
                minijinja::context! {
                    key => part.key(),
                    label => dict.get(&format!("tasks_part_{}", part.key())).cloned().unwrap_or_default(),
                    count => rows.len(),
                    rows => rows,
                }
            })
        })
        .collect();

    let template = state.templates.get_template("tasks.html")?;
    Ok(template.render(minijinja::context! {
        t => dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "tasks"),

        count_line => i18n::plural(dict, "count_tasks", open.len() as i64),
        parts => parts,
        any_open => !open.is_empty(),
        done => done.iter().map(|task| view(task, now, dict, query.open == Some(task.id))).collect::<Vec<_>>(),
        // Expand "done" if we came to a done task.
        done_open => done.iter().any(|task| query.open == Some(task.id)),
        here => "/tasks",

        // Only our own keys: for someone else's word from the address the page stays silent.
        saved => query.saved.as_deref().filter(|key| key.starts_with("task")).and_then(|key| dict.get(key).cloned()).unwrap_or_default(),
        failed => query.failed.as_deref().filter(|key| key.starts_with("told_")).and_then(|key| dict.get(key).cloned()).unwrap_or_default(),
        revert => query
            .undo
            .as_deref()
            .and_then(|token| state.undo.offer(user.id, token))
            .map(|offer| minijinja::context! {
                token => offer.token,
                label => dict.get(&offer.label_key).cloned().unwrap_or_default(),
                count => offer.count,
            }),
        undone => query.undone.clone().unwrap_or_default(),
    })?)
}

/// How long a done task still stands by its email: the person sees
/// what they ticked and can change their mind; longer, it is only noise there.
const DONE_AT_LETTER: i64 = 24 * 3600;

/// The person's tasks for the open email, across its whole conversation: what
/// is still ahead, and what was done in the last day.
pub fn of_letter(state: &AppState, user: &crate::store::users::User, letter: Option<i64>, ctx: &super::PageContext) -> Vec<minijinja::Value> {
    let Some(letter) = letter else {
        return Vec::new();
    };
    let Ok(Some(talk)) = state.store.talk_of(user.id, letter) else {
        return Vec::new();
    };
    let now = chrono::Utc::now().timestamp();
    state
        .store
        .tasks_of_talk(user.id, talk.account_id, &talk.anchors)
        .unwrap_or_default()
        .iter()
        .filter(|task| task.done_at.is_none_or(|at| now - at < DONE_AT_LETTER))
        .map(|task| view(task, now, &ctx.dict, false))
        .collect()
}

/// Where to go back after an action: to tasks or to mail, and nowhere else.
/// The address comes from the form, and accepting a foreign one would let anyone lead the person anywhere.
fn safe_back(raw: &str) -> String {
    let raw = raw.trim();
    let inside = ["/tasks", "/mail", "/today"].iter().any(|page| raw == *page || raw.starts_with(&format!("{page}?")));
    let clean = !raw.contains("//") && !raw.contains('\\') && !raw.chars().any(|c| c.is_control() || c.is_whitespace());
    if inside && clean { raw.to_string() } else { "/tasks".into() }
}

/// The same address with a condition added.
fn with(back: &str, pair: &str) -> String {
    let glue = if back.contains('?') { '&' } else { '?' };
    format!("{back}{glue}{pair}")
}

#[derive(Debug, Deserialize)]
pub struct TaskForm {
    /// `add` records, `from-letter` records from the open email,
    /// `edit` edits, `done` / `undone` marks, `drop` removes,
    /// `clear` removes all done ones.
    #[serde(default)]
    pub action: String,
    /// The task id; for `from-letter`, the email id: the button stands in the email's
    /// action form, and there is only one field there.
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub due: String,
    #[serde(default)]
    pub back: String,
}

pub async fn act(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<TaskForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let store = &state.store;
    let back = safe_back(&form.back);
    // The result travels in the address as a dictionary key. The mail screen has its own
    // names for it: `task` means success, `told` a refusal.
    let failed = |back: &str, e: &anyhow::Error| {
        let name = if back.starts_with("/mail") { "told" } else { "failed" };
        Redirect::to(&with(back, &format!("{name}={}", told_key(e)))).into_response()
    };
    let said = |back: &str, key: &str| {
        let name = if back.starts_with("/mail") { "task" } else { "saved" };
        Redirect::to(&with(back, &format!("{name}={key}"))).into_response()
    };

    match form.action.as_str() {
        "add" => match store.add_task(user.id, &form.title, parse_due(&form.due), None) {
            Ok(_) => said(&back, "task_added"),
            Err(e) => failed(&back, &e),
        },
        // From an email: the task's words are its subject until the person writes their own.
        "from-letter" => {
            let message = form.id.unwrap_or(0);
            let Ok(Some(source)) = store.task_source(user.id, message) else {
                return failed(&back, &anyhow::Error::new(i18n::told("told_no_message")));
            };
            let title = if form.title.trim().is_empty() { source.subject.clone() } else { form.title.clone() };
            let title = if title.trim().is_empty() { i18n::word("no_subject") } else { title };
            // The email stays open: the person sees the new task on it.
            let back = if back.starts_with("/mail") && !back.contains("id=") { with(&back, &format!("id={message}")) } else { back };
            match store.add_task(user.id, &title, parse_due(&form.due), Some(&source)) {
                Ok(_) => said(&back, "task_added"),
                Err(e) => failed(&back, &e),
            }
        }
        // An edited task stays expanded: the person sees what was recorded.
        "edit" => {
            let id = form.id.unwrap_or(0);
            let back = with(&back, &format!("open={id}"));
            match store.edit_task(user.id, id, &form.title, &form.notes, parse_due(&form.due)) {
                Ok(()) => said(&back, "task_saved"),
                Err(e) => failed(&back, &e),
            }
        }
        "done" | "undone" => match store.set_task_done(user.id, form.id.unwrap_or(0), form.action == "done") {
            Ok(changed) => {
                // A task from a campaign: once done, the recipient's chain moves on.
                // Removing the mark does not bring it back: the step is already taken.
                if changed && form.action == "done" {
                    if let Some(prospect) = store.task(user.id, form.id.unwrap_or(0)).ok().flatten().and_then(|task| task.prospect_id) {
                        let mark = store.events_mark(prospect).unwrap_or(i64::MAX);
                        if let Err(e) = crate::outreach::step_done(store, prospect, false) {
                            tracing::warn!("outreach: task step not recorded: {e:#}");
                        }
                        store.sign_events(prospect, mark, user.id).ok();
                    }
                }
                Redirect::to(&back).into_response()
            }
            Err(e) => failed(&back, &e),
        },
        "drop" => match store.drop_task(user.id, form.id.unwrap_or(0)) {
            Ok(Some(gone)) => match state.undo.remember(user.id, "task_removed", 1, Revert::Tasks(vec![gone])) {
                Some(token) => Redirect::to(&with(&back, &format!("undo={token}"))).into_response(),
                None => Redirect::to(&back).into_response(),
            },
            Ok(None) => Redirect::to(&back).into_response(),
            Err(e) => failed(&back, &e),
        },
        "clear" => match store.clear_done_tasks(user.id) {
            Ok(gone) => {
                let count = gone.len();
                match state.undo.remember(user.id, "tasks_cleared", count, Revert::Tasks(gone)) {
                    Some(token) => Redirect::to(&with(&back, &format!("undo={token}"))).into_response(),
                    None => Redirect::to(&back).into_response(),
                }
            }
            Err(e) => failed(&back, &e),
        },
        _ => Redirect::to(&back).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct UndoForm {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub back: String,
}

/// Bring removed tasks back.
pub async fn undo(State(state): State<AppState>, jar: CookieJar, axum::Form(form): axum::Form<UndoForm>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let back = safe_back(&form.back);
    let Some(Revert::Tasks(tasks)) = state.undo.take(user.id, &form.token, |what| matches!(what, Revert::Tasks(_))) else {
        return Redirect::to(&with(&back, "undone=0")).into_response();
    };
    match tasks.iter().try_for_each(|task| state.store.restore_task(user.id, task).map(|_| ())) {
        Ok(()) => Redirect::to(&with(&back, "undone=1")).into_response(),
        Err(e) => Redirect::to(&with(&back, &format!("failed={}", told_key(&e)))).into_response(),
    }
}

/// The refusal key: words for the person if the error has them, otherwise the general
/// "it did not work".
fn told_key(error: &anyhow::Error) -> &'static str {
    error.downcast_ref::<i18n::Told>().map(|told| told.0).unwrap_or("told_task_failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_goes_to_its_part_of_the_list_by_due_date() {
        let now = 1_800_000_000;
        let edges = (now + 3_600, now + 3_600 + 86_400);
        assert_eq!(part_of(None, now, edges), Part::Free);
        assert_eq!(part_of(Some(now - 1), now, edges), Part::Late);
        assert_eq!(part_of(Some(now), now, edges), Part::Today);
        assert_eq!(part_of(Some(now + 3_599), now, edges), Part::Today);
        assert_eq!(part_of(Some(now + 3_600), now, edges), Part::Tomorrow);
        assert_eq!(part_of(Some(now + 3_600 + 86_399), now, edges), Part::Tomorrow);
        assert_eq!(part_of(Some(now + 3_600 + 86_400), now, edges), Part::Later);
        assert_eq!(Part::ALL.map(Part::key), ["late", "today", "tomorrow", "later", "free"]);
    }

    #[test]
    fn day_boundaries_go_in_order_and_no_further_than_two_days() {
        let now = chrono::Utc::now().timestamp();
        let (tomorrow, after) = day_edges(now);
        assert!(tomorrow > now && tomorrow - now <= 86_400 + 3_600, "the start of tomorrow is within a day, with room for a clock change");
        assert!((after - tomorrow - 86_400).abs() <= 3_600);
    }

    #[test]
    fn a_due_date_is_read_from_the_date_picker_and_written_back() {
        let due = parse_due("2027-03-05T14:30").unwrap();
        assert_eq!(picked(Some(due)), "2027-03-05T14:30");
        // A day without an hour: to the end of the working day.
        assert_eq!(picked(parse_due("2027-03-05")), "2027-03-05T18:00");
        for empty in ["", "   ", "tomorrow", "2027-13-40T99:99", "<script>"] {
            assert_eq!(parse_due(empty), None, "{empty:?}");
        }
        assert_eq!(picked(None), "");
    }

    #[test]
    fn one_can_only_go_back_to_tasks_and_to_mail() {
        assert_eq!(safe_back("/tasks"), "/tasks");
        assert_eq!(safe_back("/tasks?open=3"), "/tasks?open=3");
        assert_eq!(safe_back("/mail?folder=inbox&id=7"), "/mail?folder=inbox&id=7");
        assert_eq!(safe_back("/today"), "/today");
        for bad in ["", "https://evil.test/tasks", "/tasks//evil.test", "/tasksx", "/settings", "/mail\\x", "/mail? x"] {
            assert_eq!(safe_back(bad), "/tasks", "{bad:?}");
        }
        assert_eq!(with("/tasks", "undo=a"), "/tasks?undo=a");
        assert_eq!(with("/mail?id=1", "saved=x"), "/mail?id=1&saved=x");
    }

    #[test]
    fn a_refusal_travels_in_the_address_as_a_dictionary_key() {
        let told = anyhow::Error::new(std::io::Error::other("disk"));
        assert_eq!(told_key(&told), "told_task_failed");
        let check = || -> anyhow::Result<()> {
            anyhow::ensure!(false, i18n::told("told_task_empty"));
            Ok(())
        };
        assert_eq!(told_key(&check().unwrap_err()), "told_task_empty");
        // Every key that may travel into the address has words.
        for (locale, _) in crate::i18n::available() {
            let dict = i18n::dictionary(locale);
            for key in ["told_task_failed", "told_task_empty", "told_task_many", "told_no_task", "told_no_message", "task_added", "task_saved"] {
                assert!(dict.get(key).is_some_and(|word| !word.is_empty()), "{locale}: no words for {key}");
            }
        }
    }
}
