// SPDX-License-Identifier: AGPL-3.0-only
//! The address book.
//!
//! The book assembles itself from correspondence, but there was nowhere to open it: suggestions
//! in the address field were all the person saw of it. A name taken from
//! a newsletter's signature stayed forever, and someone not yet written to
//! could not be recorded anywhere. Here the book lies as a list: find a person,
//! write to them, open the correspondence with them, fix the name, remove the extra ones.
//!
//! Groups and vCard exchange live here too: they used to be a section of
//! the settings, although they have nothing to do with settings.
//!
//! The "Shared" tab is a directory for everyone: one's own people with mailbox addresses and
//! addresses recorded by hand (`store::directory`). Anyone can add to it,
//! the author and the administrator can edit.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use super::undo::Revert;
use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::i18n;
use crate::store::contacts::{BookQuery, Contact, Order, Show};
use crate::store::directory::{Entry as Shared, Kind};
use crate::store::models::Role;

/// How many people per page: the same as emails in the list.
const PAGE_SIZE: i64 = 100;

#[derive(Deserialize, Default)]
pub struct BookParams {
    #[serde(default)]
    pub lang: Option<String>,
    /// Search words: a name, an address or a workplace.
    #[serde(default)]
    pub q: String,
    /// Whom we show: `written` are those written to, `own` those recorded
    /// by hand, `shared` the shared directory, `groups` the groups. Empty means everyone.
    #[serde(default)]
    pub show: String,
    /// The order: `often`, `recent`. Empty means by name.
    #[serde(default)]
    pub sort: String,
    #[serde(default, deserialize_with = "super::maybe")]
    pub page: Option<i64>,
    /// Which record to show expanded: the one just edited.
    #[serde(default, deserialize_with = "super::maybe")]
    pub open: Option<i64>,
    /// The result of the last action: what worked and what did not.
    #[serde(default)]
    pub saved: Option<String>,
    #[serde(default)]
    pub failed: Option<String>,
    /// The undo key: just removed people or a deleted group can still
    /// be brought back.
    #[serde(default)]
    pub undo: Option<String>,
    /// How undo ended: `1` brought back, `0` the time ran out.
    #[serde(default)]
    pub undone: Option<String>,
}

impl BookParams {
    /// The book address with some conditions replaced: `Some` sets a value, `None`
    /// removes it. Changing the filter, order or words goes back to the first
    /// page; the result of the previous action does not carry into the address.
    fn url(&self, change: &[(&'static str, Option<&str>)]) -> String {
        let page = self.page.filter(|p| *p > 1).map(|p| p.to_string()).unwrap_or_default();
        let mut pairs: Vec<(&'static str, String)> = [
            ("q", self.q.trim().to_string()),
            ("show", self.show.clone()),
            ("sort", self.sort.clone()),
            ("page", page),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect();

        if !change.is_empty() && !change.iter().any(|(key, _)| *key == "page") {
            pairs.retain(|(key, _)| *key != "page");
        }
        for (key, value) in change {
            pairs.retain(|(k, _)| k != key);
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                pairs.push((key, value.to_string()));
            }
        }

        if pairs.is_empty() {
            return "/contacts".into();
        }
        let tail: Vec<String> = pairs.iter().map(|(key, value)| format!("{key}={}", urlencode(value))).collect();
        format!("/contacts?{}", tail.join("&"))
    }

    fn url_open(&self, change: &[(&'static str, Option<&str>)]) -> String {
        let url = self.url(change);
        if url.contains('?') { format!("{url}&") } else { format!("{url}?") }
    }
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(params): Query<BookParams>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let locale = resolve_locale(&jar, &headers, &LangQuery { lang: params.lang.clone() });
    let ctx = page_context(locale, &jar);

    match build(&state, &user, &ctx, &params) {
        Ok(html) => Html(html).into_response(),
        Err(e) => render_error(e),
    }
}

fn build(
    state: &AppState,
    user: &crate::store::users::User,
    ctx: &super::PageContext,
    params: &BookParams,
) -> anyhow::Result<String> {
    let dict = &ctx.dict;
    let groups_open = params.show == "groups";
    let shared_open = params.show == "shared";
    let admin = matches!(user.role, Role::Admin);

    let query = BookQuery {
        words: params.q.clone(),
        show: Show::parse(&params.show),
        order: Order::parse(&params.sort),
    };

    let page = params.page.unwrap_or(1).max(1);
    // The directory is small and is filtered whole: the page is cut here.
    let directory: Vec<Shared> = if shared_open { state.store.directory(&user.space, &params.q)? } else { Vec::new() };
    let total = if groups_open {
        0
    } else if shared_open {
        directory.len() as i64
    } else {
        state.store.count_people(user.id, &query)?
    };
    let pages = ((total + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
    // A page past the edge is the last one: the last people were removed from the last
    // page, and the return address already leads into emptiness while the book is not empty.
    let page = page.min(pages);

    let folk: Vec<minijinja::Value> = directory
        .iter()
        .skip(((page - 1) * PAGE_SIZE) as usize)
        .take(PAGE_SIZE as usize)
        .map(|entry| {
            let named = !entry.name.is_empty();
            // A shared mailbox without a name is called just that, "Shared mailbox": the address by
            // itself does not say there are several people behind it.
            let title = match entry.kind {
                _ if named => entry.name.clone(),
                Kind::Mailbox => text(dict, "book_mailbox"),
                _ => entry.email.clone(),
            };
            let mark = match entry.kind {
                Kind::Staff if entry.person == user.id => text(dict, "book_mark_you"),
                Kind::Staff => text(dict, "book_mark_staff"),
                Kind::Mailbox if named => text(dict, "book_mark_mailbox"),
                _ => String::new(),
            };
            minijinja::context! {
                id => entry.id,
                email => entry.email,
                name => entry.name,
                title => title,
                addr => if title == entry.email { String::new() } else { entry.email.clone() },
                initial => super::views::first_letter(&title),
                tone => super::shell::tone_of_text(&entry.email),
                company => entry.company,
                notes => entry.notes,
                mark => mark,
                // Only what has something recorded by hand is expanded.
                written => entry.id != 0,
                editable => entry.editable_by(user.id, admin),
                // One's own person's name is their own; a record does not edit it.
                staff => entry.kind == Kind::Staff,
                keeper => entry.added_name,
                open => entry.id != 0 && params.open == Some(entry.id),
                write => format!("/mail?compose=new&rcpt={}", urlencode(&entry.email)),
                find => format!("/mail?q={}", urlencode(&entry.email)),
            }
        })
        .collect();

    let people: Vec<minijinja::Value> = if groups_open || shared_open {
        Vec::new()
    } else {
        state
            .store
            .list_people(user.id, &query, PAGE_SIZE, (page - 1) * PAGE_SIZE)?
            .into_iter()
            .map(|p| {
                // Without a name the person is called by address, and then the address is not
                // written a second time next to it.
                let named = !p.name.trim().is_empty();
                let title = if named { p.name.clone() } else { p.email.clone() };

                // What confirms the acquaintance: how many emails to them and from them.
                let mut meta = Vec::new();
                if p.sent > 0 {
                    meta.push(format!("{} {}", text(dict, "book_sent"), p.sent));
                }
                if p.received > 0 {
                    meta.push(format!("{} {}", text(dict, "book_received"), p.received));
                }

                minijinja::context! {
                    id => p.id,
                    email => p.email,
                    name => p.name,
                    title => title,
                    named => named,
                    initial => super::views::first_letter(&title),
                    tone => super::shell::tone_of_text(&p.email),
                    company => p.company,
                    notes => p.notes,
                    own => !p.auto,
                    meta => meta.join(" · "),
                    last => p.last_seen_at.map(|at| crate::when::date_short(at, dict)).unwrap_or_default(),
                    open => params.open == Some(p.id),
                    // Write to them and find the whole correspondence with them.
                    write => format!("/mail?compose=new&rcpt={}", urlencode(&p.email)),
                    find => format!("/mail?q={}", urlencode(&p.email)),
                }
            })
            .collect()
    };

    let groups: Vec<minijinja::Value> = if groups_open {
        state
            .store
            .list_groups(user.id)?
            .into_iter()
            .map(|g| minijinja::context! {
                id => g.id,
                name => g.name,
                emails => g.emails.join(", "),
                count => g.emails.len(),
            })
            .collect()
    } else {
        Vec::new()
    };

    let sort_key = query.order.as_str();
    let show_key = if groups_open {
        "groups"
    } else if shared_open {
        "shared"
    } else {
        query.show.as_str()
    };

    // The number in the header is people in the whole book, not in the filter: the filter changes
    // with tabs, the book stays the same. The directory has its own book.
    let everyone = if !shared_open {
        state.store.count_contacts(user.id).unwrap_or(0)
    } else if params.q.trim().is_empty() {
        total
    } else {
        state.store.directory(&user.space, "").map(|all| all.len() as i64).unwrap_or(0)
    };

    let template = state.templates.get_template("contacts.html")?;
    Ok(template.render(minijinja::context! {
        t => dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "contacts"),

        count_line => i18n::plural(dict, "count_people", everyone),
        found_line => (!groups_open && !params.q.trim().is_empty())
            .then(|| format!("{} {total}", text(dict, "book_found"))),
        query => params.q.clone(),
        searching => !params.q.trim().is_empty(),

        show => show_key,
        tabs => [("all", "book_all"), ("written", "book_written"), ("own", "book_own"), ("shared", "book_shared"), ("groups", "groups_title")]
            .iter()
            .map(|(key, word)| minijinja::context! {
                label => text(dict, word),
                href => params.url(&[("show", if *key == "all" { None } else { Some(*key) })]),
                on => *key == show_key,
            })
            .collect::<Vec<_>>(),
        sort => sort_key,
        sorts => ["name", "often", "recent"]
            .iter()
            .map(|key| minijinja::context! {
                key => key,
                href => params.url(&[("sort", if *key == "name" { None } else { Some(*key) })]),
                on => *key == sort_key,
            })
            .collect::<Vec<_>>(),

        people => people,
        groups => groups,
        groups_open => groups_open,
        folk => folk,
        shared_open => shared_open,
        is_admin => admin,
        // Whether one's own people are shown in the directory: the administrator sees the switch.
        staff_on => shared_open && state.store.directory_staff(),

        here => params.url(&[]),
        clear => params.url(&[("q", None)]),
        page => page,
        pages => pages,
        has_prev => page > 1,
        has_next => page < pages,
        page_base => params.url_open(&[("page", None)]),

        saved => params.saved.clone().unwrap_or_default(),
        failed => params.failed.clone().unwrap_or_default(),
        // Bringing back what was removed: lives a couple of minutes and only for whoever removed it.
        revert => params
            .undo
            .as_deref()
            .and_then(|token| state.undo.offer(user.id, token))
            .map(|offer| minijinja::context! {
                token => offer.token,
                label => text(dict, &offer.label_key),
                count => offer.count,
            }),
        undone => params.undone.clone().unwrap_or_default(),
    })?)
}

fn text(dict: &std::collections::HashMap<String, String>, key: &str) -> String {
    dict.get(key).cloned().unwrap_or_else(|| key.to_string())
}

/// Where to go back after an action: only to the book itself. The address comes from
/// the form, and accepting a foreign one would lead the person anywhere.
fn safe_back(raw: &str) -> String {
    let raw = raw.trim();
    let inside = raw == "/contacts" || raw.starts_with("/contacts?");
    let clean = !raw.contains("//")
        && !raw.contains('\\')
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace());

    if inside && clean { raw.to_string() } else { "/contacts".into() }
}

/// The same address with a condition added.
fn with(back: &str, pair: &str) -> String {
    let glue = if back.contains('?') { '&' } else { '?' };
    format!("{back}{glue}{pair}")
}

/// A record in the book: new or edited.
#[derive(Debug, Deserialize)]
pub struct PersonForm {
    /// The record id; none means we create a new person.
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub notes: String,
    /// The "for everyone" checkbox: a new person is written into the shared directory.
    #[serde(default)]
    pub shared: Option<String>,
    #[serde(default)]
    pub back: String,
}

pub async fn save(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<PersonForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // "For everyone": the record goes into the directory, and we show it there.
    if form.shared.is_some() && form.id.is_none() {
        return match put_shared(&state, &user, None, &form.email, Some(&form.name), &form.company, &form.notes) {
            Ok(_) => Redirect::to(&format!("/contacts?show=shared&saved={}", urlencode(&i18n::word("book_shared_added")))).into_response(),
            Err(e) => Redirect::to(&with(&safe_back(&form.back), &format!("failed={}", urlencode(&super::explain(&e))))).into_response(),
        };
    }

    let back = safe_back(&form.back);
    match state
        .store
        .save_person(user.id, form.id, &form.email, &form.name, &form.company, &form.notes)
    {
        Ok(id) => {
            let word = i18n::word(if form.id.is_some() { "book_saved" } else { "book_added" });
            let back = with(&back, &format!("saved={}", urlencode(&word)));
            // An edited record stays expanded: the person sees what
            // exactly was saved. A new one need not be expanded: it still has to be
            // found in the list, and search by name does that better.
            let back = if form.id.is_some() { with(&back, &format!("open={id}")) } else { back };
            Redirect::to(&back).into_response()
        }
        Err(e) => {
            let back = with(&back, &format!("failed={}", urlencode(&super::explain(&e))));
            let back = match form.id {
                Some(id) => with(&back, &format!("open={id}")),
                None => back,
            };
            Redirect::to(&back).into_response()
        }
    }
}

/// Writes to the shared directory and to the action log: the directory is one for
/// everyone, and the question "who changed the accounting address" must have an answer.
/// A name of `None` means "leave as it was": a record about one's own person has no name
/// in the form.
fn put_shared(
    state: &AppState,
    user: &crate::store::users::User,
    id: Option<i64>,
    email: &str,
    name: Option<&str>,
    company: &str,
    notes: &str,
) -> anyhow::Result<i64> {
    let admin = matches!(user.role, Role::Admin);
    let before = match id {
        Some(id) => state.store.shared_by_id(id)?,
        None => None,
    };
    let name = name.map(str::to_string).or_else(|| before.as_ref().map(|entry| entry.name.clone())).unwrap_or_default();
    let saved = state.store.save_shared(user.id, admin, id, email, &name, company, notes)?;

    let address = email.trim().to_lowercase();
    match before {
        // The previous address goes into the details: swapping an address in the shared book
        // is what the log is read for.
        Some(old) if old.email != address => crate::audit::note(&state.store, Some(user), "directory_changed", &address, &old.email),
        Some(_) => crate::audit::note(&state.store, Some(user), "directory_changed", &address, ""),
        None => crate::audit::note(&state.store, Some(user), "directory_added", &address, ""),
    }
    Ok(saved)
}

/// A shared directory record: an edit.
#[derive(Debug, Deserialize)]
pub struct SharedForm {
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    #[serde(default)]
    pub email: String,
    /// No field means the name stays as it was.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub back: String,
}

pub async fn shared_save(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<SharedForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = safe_back(&form.back);
    match put_shared(&state, &user, form.id, &form.email, form.name.as_deref(), &form.company, &form.notes) {
        Ok(id) => {
            let word = i18n::word(if form.id.is_some() { "book_saved" } else { "book_shared_added" });
            let back = with(&back, &format!("saved={}", urlencode(&word)));
            Redirect::to(&with(&back, &format!("open={id}"))).into_response()
        }
        Err(e) => {
            let back = with(&back, &format!("failed={}", urlencode(&super::explain(&e))));
            let back = match form.id {
                Some(id) => with(&back, &format!("open={id}")),
                None => back,
            };
            Redirect::to(&back).into_response()
        }
    }
}

/// Remove from the shared directory: one record with a button in it, several with
/// checkboxes. And give time to change one's mind.
#[derive(Debug, Deserialize)]
pub struct SharedDropForm {
    #[serde(default)]
    pub id: Vec<i64>,
    #[serde(default)]
    pub back: String,
}

pub async fn shared_delete(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<SharedDropForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = safe_back(&form.back);
    let admin = matches!(user.role, Role::Admin);
    let mut gone = Vec::new();
    let mut refused = None;
    for id in form.id {
        match state.store.drop_shared(user.id, admin, id) {
            Ok(Some(entry)) => {
                crate::audit::note(&state.store, Some(&user), "directory_dropped", &entry.email, &entry.name);
                gone.push(entry);
            }
            // The record is already gone: nothing to remove.
            Ok(None) => {}
            Err(e) => refused = Some(e),
        }
    }

    // What was removed can be brought back even if some removals were refused: the refusal
    // is said in words, and the "undo" line stands next to it.
    let count = gone.len();
    let back = match state.undo.remember(user.id, "book_shared_removed", count, Revert::Shared(gone)) {
        Some(token) => with(&back, &format!("undo={token}")),
        None => back,
    };
    match refused {
        Some(e) => Redirect::to(&with(&back, &format!("failed={}", urlencode(&super::explain(&e))))).into_response(),
        None => Redirect::to(&back).into_response(),
    }
}

/// Copy a person from one's own book into the shared one, with what stands in their
/// record on screen: the name, the address, the workplace. The note stays one's own:
/// it was written for oneself. The record in one's own book does not change.
pub async fn share(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<PersonForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = safe_back(&form.back);
    let back = match put_shared(&state, &user, None, &form.email, Some(&form.name), &form.company, "") {
        Ok(_) => with(&back, &format!("saved={}", urlencode(&i18n::word("book_shared_added")))),
        Err(e) => with(&back, &format!("failed={}", urlencode(&super::explain(&e)))),
    };
    // The record copied from stays expanded: the person sees
    // that nothing happened to their own.
    let back = match form.id {
        Some(id) => with(&back, &format!("open={id}")),
        None => back,
    };
    Redirect::to(&back).into_response()
}

/// Whether to show one's own people in the directory: the administrator decides.
#[derive(Debug, Deserialize)]
pub struct StaffForm {
    #[serde(default)]
    pub on: Option<String>,
}

pub async fn staff(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<StaffForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    // For a non-administrator there is no such page, just like the console.
    if !matches!(user.role, Role::Admin) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    let on = form.on.is_some();
    match state.store.set_directory_staff(on) {
        Ok(()) => {
            crate::audit::note(&state.store, Some(&user), "directory_people", "", if on { "on" } else { "off" });
            let word = i18n::word(if on { "book_staff_shown" } else { "book_staff_hidden" });
            Redirect::to(&format!("/contacts?show=shared&saved={}", urlencode(&word))).into_response()
        }
        Err(e) => Redirect::to(&format!("/contacts?show=shared&failed={}", urlencode(&super::explain(&e)))).into_response(),
    }
}

/// Remove from the book: one person with the button in their record, several with checkboxes.
#[derive(Debug, Deserialize)]
pub struct DropForm {
    #[serde(default)]
    pub id: Vec<i64>,
    #[serde(default)]
    pub back: String,
}

pub async fn delete(
    State(state): State<AppState>,
    jar: CookieJar,
    axum_extra::extract::Form(form): axum_extra::extract::Form<DropForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = safe_back(&form.back);
    match state.store.hide_people(user.id, &form.id) {
        Ok(gone) => {
            // We remove at once, without asking "are you sure?", and give time
            // to change one's mind: the line with the "undo" button brings everyone back at once.
            let count = gone.len();
            match state.undo.remember(user.id, "book_removed", count, Revert::People(gone)) {
                Some(token) => Redirect::to(&with(&back, &format!("undo={token}"))).into_response(),
                // There was nobody to remove: the record is already gone or belongs to someone else.
                None => Redirect::to(&back).into_response(),
            }
        }
        Err(e) => Redirect::to(&with(&back, &format!("failed={}", urlencode(&super::explain(&e))))).into_response(),
    }
}

/// Bring back what was removed: people into the book, a deleted group into its place.
#[derive(Debug, Deserialize)]
pub struct UndoForm {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub back: String,
}

pub async fn undo(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<UndoForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let back = safe_back(&form.back);
    let mine = |what: &Revert| matches!(what, Revert::People(_) | Revert::Group { .. } | Revert::Shared(_));

    let done = match state.undo.take(user.id, &form.token, mine) {
        Some(Revert::People(people)) => state.store.restore_people(user.id, &people).map(|_| ()),
        Some(Revert::Shared(entries)) => entries.iter().try_for_each(|entry| {
            state.store.restore_shared(entry)?;
            crate::audit::note(&state.store, Some(&user), "directory_added", &entry.email, "");
            Ok(())
        }),
        Some(Revert::Group { name, emails }) => state.store.put_group(user.id, &name, &emails),
        // The time ran out or the key is not ours: we touch nothing and say so.
        _ => return Redirect::to(&with(&back, "undone=0")).into_response(),
    };

    match done {
        Ok(()) => Redirect::to(&with(&back, "undone=1")).into_response(),
        Err(e) => Redirect::to(&with(&back, &format!("failed={}", urlencode(&super::explain(&e))))).into_response(),
    }
}

/// Which book we export: one's own or the shared directory.
#[derive(Debug, Deserialize, Default)]
pub struct CardsQuery {
    #[serde(default)]
    pub shared: Option<String>,
}

/// Exporting contacts as vCards.
pub async fn export(State(state): State<AppState>, jar: CookieJar, Query(query): Query<CardsQuery>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let shared = query.shared.is_some();
    let contacts = match if shared { state.store.directory_cards(&user.space) } else { state.store.all_contacts(user.id) } {
        Ok(list) => list,
        Err(e) => return render_error(e),
    };
    let file = if shared { "mailrust-directory.vcf" } else { "mailrust-contacts.vcf" };

    (
        [
            (axum::http::header::CONTENT_TYPE, "text/vcard; charset=utf-8".to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{file}\""),
            ),
        ],
        crate::vcard::export(&contacts),
    )
        .into_response()
}

/// Importing other people's vCards.
pub async fn import(
    State(state): State<AppState>,
    jar: CookieJar,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let mut text = String::new();
    let mut shared = false;
    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name() {
            Some("file") => text = field.text().await.unwrap_or_default(),
            Some("shared") => shared = true,
            _ => {}
        }
    }

    let cards = crate::vcard::parse(&text);
    if cards.is_empty() {
        let tab = if shared { "show=shared&" } else { "" };
        return Redirect::to(&format!("/contacts?{tab}failed={}", urlencode(&i18n::word("vcard_empty")))).into_response();
    }

    // Only the administrator writes into the shared directory in bulk: the others
    // add one address at a time: a book for everyone must not be filled up
    // with someone's whole export.
    if shared {
        if !matches!(user.role, Role::Admin) {
            return Redirect::to(&format!("/contacts?show=shared&failed={}", urlencode(&i18n::word("told_shared_import")))).into_response();
        }
        let mut added = 0usize;
        for card in cards {
            // A taken address and a full book are not the import's trouble:
            // the rest goes in, and how much went in is said as a number.
            if state.store.save_shared(user.id, true, None, &card.email, &card.name, &card.company, &card.notes).is_ok() {
                added += 1;
            }
        }
        if added > 0 {
            crate::audit::note(&state.store, Some(&user), "directory_imported", "", &added.to_string());
        }
        let hint = format!("{} {added}", i18n::word("vcard_added"));
        return Redirect::to(&format!("/contacts?show=shared&saved={}", urlencode(&hint))).into_response();
    }

    let mut added = 0usize;
    for card in cards {
        let contact = Contact {
            email: card.email,
            name: card.name,
            company: card.company,
            notes: card.notes,
        };
        if state.store.put_contact(user.id, &contact).is_ok() {
            added += 1;
        }
    }

    tracing::info!("vCards imported: {added}");
    let hint = format!("{} {added}", i18n::word("vcard_added"));
    // After an import we show those recorded by hand: the imported vCards
    // lie exactly there, not somewhere among hundreds of addresses from correspondence.
    Redirect::to(&format!("/contacts?show=own&saved={}", urlencode(&hint))).into_response()
}

/// Contact groups: create, change members, remove.
#[derive(Debug, Deserialize)]
pub struct GroupForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    /// Addresses as a list: separated by commas, semicolons or new lines.
    #[serde(default)]
    pub emails: String,
}

pub async fn group(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<GroupForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The undo key exists only for deletion: a group, like a person, is removed
    // at once with time given to bring it back.
    let mut undo = None;
    let result = match form.action.as_str() {
        "put" => {
            let emails: Vec<String> = form
                .emails
                .split(['\n', ',', ';'])
                .map(|part| part.trim().to_string())
                .filter(|part| part.contains('@'))
                .collect();
            state.store.put_group(user.id, &form.name, &emails)
        }
        "delete" => state.store.delete_group(user.id, form.id).map(|gone| {
            if let Some(group) = gone {
                let what = Revert::Group { name: group.name, emails: group.emails };
                undo = state.undo.remember(user.id, "groups_deleted", 1, what);
            }
        }),
        _ => Ok(()),
    };

    match result {
        Ok(()) => match undo {
            Some(token) => Redirect::to(&format!("/contacts?show=groups&undo={token}")).into_response(),
            None => Redirect::to("/contacts?show=groups").into_response(),
        },
        Err(e) => Redirect::to(&format!(
            "/contacts?show=groups&failed={}",
            urlencode(&super::explain(&e))
        ))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_book_address_is_built_from_conditions_and_cleaned_of_empty_ones() {
        let params = BookParams {
            q: "ольга".into(),
            show: "written".into(),
            page: Some(3),
            ..Default::default()
        };

        assert_eq!(params.url(&[]), "/contacts?q=%D0%BE%D0%BB%D1%8C%D0%B3%D0%B0&show=written&page=3");
        // Changing the filter goes back to the first page.
        assert_eq!(params.url(&[("show", None)]), "/contacts?q=%D0%BE%D0%BB%D1%8C%D0%B3%D0%B0");
        assert_eq!(
            params.url(&[("sort", Some("often"))]),
            "/contacts?q=%D0%BE%D0%BB%D1%8C%D0%B3%D0%B0&show=written&sort=often"
        );
        // Paging: the rest stays.
        assert_eq!(params.url_open(&[("page", None)]), "/contacts?q=%D0%BE%D0%BB%D1%8C%D0%B3%D0%B0&show=written&");
        assert_eq!(BookParams::default().url(&[]), "/contacts");
        assert_eq!(BookParams::default().url_open(&[]), "/contacts?");
    }

    #[test]
    fn one_can_only_go_back_into_the_book() {
        assert_eq!(safe_back("/contacts?show=own&page=2"), "/contacts?show=own&page=2");
        assert_eq!(safe_back("/contacts"), "/contacts");
        assert_eq!(safe_back("https://evil.test/contacts"), "/contacts");
        assert_eq!(safe_back("/contacts//evil.test"), "/contacts");
        assert_eq!(safe_back("/contactsx"), "/contacts");
        assert_eq!(safe_back("/settings"), "/contacts");
    }
}
