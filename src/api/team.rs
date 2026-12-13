// SPDX-License-Identifier: AGPL-3.0-only
//! Shared work on a mailbox: assign an email, discuss it within the team,
//! see that someone is already replying to it.
//!
//! People write to a shared address all at once, and without an agreement two people reply
//! to one email and nobody to another. There are three agreements: "this email
//! was taken by so-and-so" (assignment), "here is what I know about it" (discussion) and "I
//! am already writing a reply" (presence). The first two lie in the database, the third lives
//! for half a minute in memory: it is about "now", and after a restart it is gone.
//!
//! All of this exists only where there is someone to work with: for a mailbox that
//! one person has access to, nothing appears on screen.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{AppState, PageContext, current_user};
use crate::store::team::Talk;
use crate::store::users::User;

/// How many seconds "replying" lasts: the editor reminds about itself more often,
/// so someone who went silent (closed the tab, lost the network) disappears by themselves.
const PRESENCE_TTL: i64 = 25;

/// What in shared work is about "now" and therefore lives in memory.
pub struct Presence {
    /// Who is writing a reply: (mailbox, email id) → people and until which second.
    seats: Mutex<HashMap<(i64, String), Vec<(i64, String, i64)>>>,
    /// When something in a person's shared mailboxes was last changed by
    /// someone else: assigned, released, left a note. The page asks
    /// about it together with new mail and redraws the list: without this
    /// "Ivan took it" would appear for the others only with the next email.
    stirred: Mutex<HashMap<i64, i64>>,
    /// What to tell the person right on the open page: "an email was assigned
    /// to you", "you were called into a discussion". A browser notification about it
    /// goes out too, but not everyone allows it, and calling a person by
    /// name without reaching them is not acceptable. It lives two minutes: the page
    /// asks every half minute.
    ///
    /// The lines are numbered, and the page names the number of the last one it
    /// heard: by time, one and the same line would get into two polls
    /// in a row (what was said in the second of a poll) and pop up twice.
    notices: Mutex<Said>,
    /// The language the person last opened the page in: so as to
    /// write only a change to the database, not every visit.
    tongues: Mutex<HashMap<i64, &'static str>>,
}

/// What was said to people, and the number of the last line.
struct Said {
    last: i64,
    by_user: HashMap<i64, Vec<Notice>>,
}

/// A line for a person on an open page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// The line number: it grows; the page remembers the last one.
    n: i64,
    at: i64,
    /// The dictionary key: what happened.
    pub word: &'static str,
    /// The email in question, and its subject.
    pub message_id: i64,
    pub subject: String,
}

/// How many seconds a line waits for the page to ask about it.
const NOTICE_TTL: i64 = 120;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Presence {
    pub fn new() -> Self {
        Self {
            seats: Mutex::default(),
            stirred: Mutex::default(),
            // The count starts from the clock, not from zero: after a restart the numbers
            // must be bigger than those pages have already heard, otherwise
            // new lines would seem old to them.
            notices: Mutex::new(Said { last: chrono::Utc::now().timestamp_millis(), by_user: HashMap::new() }),
            tongues: Mutex::default(),
        }
    }

    /// The person opened a page in this language. `true` means the language differs from
    /// last time (or it is their first visit since startup): it is worth
    /// recording.
    pub fn speaks(&self, user_id: i64, locale: &'static str) -> bool {
        let Ok(mut tongues) = self.tongues.lock() else { return false };
        tongues.insert(user_id, locale) != Some(locale)
    }

    /// The person is writing a reply to an email: we mark it for the next half minute.
    pub fn mark(&self, talk: &Talk, user_id: i64, name: &str) {
        self.mark_until(talk, user_id, name, now() + PRESENCE_TTL);
    }

    fn mark_until(&self, talk: &Talk, user_id: i64, name: &str, until: i64) {
        let Ok(mut seats) = self.seats.lock() else { return };
        let at = now();
        // Along the way we sweep out those who went silent: without this the memory would pile up
        // everyone who ever opened a reply.
        seats.retain(|_, people| {
            people.retain(|(_, _, until)| *until > at);
            !people.is_empty()
        });
        // In a conversation a person sits in one place: started replying to
        // another of its emails, and the previous mark goes away.
        for anchor in &talk.anchors {
            if let Some(people) = seats.get_mut(&(talk.account_id, anchor.clone())) {
                people.retain(|(id, _, _)| *id != user_id);
            }
        }
        seats.entry((talk.account_id, talk.anchor.clone())).or_default().push((user_id, name.to_string(), until));
    }

    /// The person closed the reply or sent it.
    pub fn clear(&self, talk: &Talk, user_id: i64) {
        let Ok(mut seats) = self.seats.lock() else { return };
        for anchor in &talk.anchors {
            if let Some(people) = seats.get_mut(&(talk.account_id, anchor.clone())) {
                people.retain(|(id, _, _)| *id != user_id);
            }
        }
    }

    /// Something changed for these people in a shared mailbox.
    pub fn stir(&self, people: impl IntoIterator<Item = i64>) {
        let Ok(mut stirred) = self.stirred.lock() else { return };
        let at = now();
        for user_id in people {
            stirred.insert(user_id, at);
        }
    }

    /// Whether something changed for the person since this second. The second itself
    /// counts: an extra list redraw is cheaper than a missed one.
    pub fn stirred_since(&self, user_id: i64, since: i64) -> bool {
        self.stirred.lock().ok().and_then(|stirred| stirred.get(&user_id).copied()).is_some_and(|at| at >= since)
    }

    /// Tell the person, on the page, if they have it open.
    pub fn notify(&self, user_id: i64, word: &'static str, message_id: i64, subject: &str) {
        let Ok(mut said) = self.notices.lock() else { return };
        let at = now();
        said.by_user.retain(|_, list| {
            list.retain(|notice| notice.at > at - NOTICE_TTL);
            !list.is_empty()
        });
        said.last += 1;
        let n = said.last;
        let list = said.by_user.entry(user_id).or_default();
        // The same thing about the same email is not repeated while the previous one is unheard:
        // assigned, cancelled, assigned again: one line.
        list.retain(|notice| !(notice.word == word && notice.message_id == message_id));
        list.push(Notice { n, at, word, message_id, subject: subject.to_string() });
    }

    /// What was said to the person after the line with this number, and the number
    /// of the last line for now: the page will name it next time.
    /// `None` means the page asks for the first time: what was said before it is not
    /// addressed to it, it only learns from which number to listen.
    pub fn notices_after(&self, user_id: i64, heard: Option<i64>) -> (Vec<Notice>, i64) {
        let Ok(said) = self.notices.lock() else { return (Vec::new(), heard.unwrap_or(0)) };
        let at = now();
        let fresh = match heard {
            Some(heard) => said
                .by_user
                .get(&user_id)
                .map(|list| list.iter().filter(|notice| notice.n > heard && notice.at > at - NOTICE_TTL).cloned().collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        (fresh, said.last)
    }

    /// Who, besides the person themselves, is writing a reply in this conversation.
    pub fn others(&self, talk: &Talk, me: i64) -> Vec<String> {
        let Ok(seats) = self.seats.lock() else { return Vec::new() };
        let at = now();
        let mut people: Vec<(i64, &str)> = Vec::new();
        for anchor in &talk.anchors {
            for (id, name, until) in seats.get(&(talk.account_id, anchor.clone())).map(Vec::as_slice).unwrap_or_default() {
                if *id != me && *until > at && !people.iter().any(|(seen, _)| seen == id) {
                    people.push((*id, name.as_str()));
                }
            }
        }
        // The order is by name: from poll to poll the "writing a reply" line does not
        // reshuffle, in whatever order the conversation's emails came.
        people.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
        people.into_iter().map(|(_, name)| name.to_string()).collect()
    }
}

/// What the person is called in the discussion and in "replying".
fn name_of(user: &User) -> String {
    let name = user.display_name.trim();
    if name.is_empty() { user.login.clone() } else { name.to_string() }
}

/// Shared work on the panel's email, for the template. Empty (`on` is false)
/// when there is nobody to work with and no traces of earlier work: there will be no blocks
/// on screen at all.
pub fn view(state: &AppState, user: &User, letter: Option<i64>, ctx: &PageContext) -> minijinja::Value {
    let off = || minijinja::context! { on => false };
    let Some(letter) = letter else { return off() };
    let Ok(Some(talk)) = state.store.talk_of(user.id, letter) else { return off() };

    let mates = state.store.teammates(talk.account_id).unwrap_or_default();
    let shared = mates.len() > 1;
    let assignee = state.store.assignment_of(&talk).ok().flatten();
    let comments = state.store.comments_of(&talk).unwrap_or_default();
    if !shared && assignee.is_none() && comments.is_empty() {
        return off();
    }
    // Someone else's note is removed by whoever manages the mailbox.
    let manages = state.store.may_manage(user.id, talk.account_id).unwrap_or(false);

    minijinja::context! {
        on => true,
        shared => shared,
        message => letter,
        // Assigning is allowed for someone who may reply to the email, and only
        // to someone who also may. With one replier there is nobody to assign to.
        can_assign => mates.iter().filter(|mate| mate.can_write).count() > 1
            && state.store.may_write(user.id, talk.account_id).unwrap_or(false),
        mates => mates
            .iter()
            .filter(|mate| mate.can_write)
            .map(|mate| minijinja::context! { id => mate.id, login => mate.login.clone(), me => mate.id == user.id })
            .collect::<Vec<_>>(),
        assignee => assignee.map(|a| minijinja::context! { id => a.user_id, login => a.login, me => a.user_id == user.id }),
        comments => comments
            .iter()
            .map(|c| minijinja::context! {
                id => c.id,
                author => c.author.clone(),
                when => crate::when::brief(c.created_at, &ctx.dict),
                when_full => crate::when::full(c.created_at, &ctx.dict),
                body => c.body.clone(),
                mine => c.user_id == user.id || manages,
            })
            .collect::<Vec<_>>(),
        replying => state.presence.others(&talk, user.id),
    }
}

/// Assigns the conversations of the named emails to a person (`None` removes
/// the assignment). Returns with how many emails it did not work: someone else's email,
/// no right to change the mailbox, the person has no access to the mailbox.
pub fn assign_many(state: &AppState, user: &User, ids: &[i64], who: Option<i64>) -> anyhow::Result<usize> {
    let mut failed = 0usize;
    // The emails of one conversation are one assignment: we do not go over it a second time.
    let mut done: HashSet<(i64, String)> = HashSet::new();
    let mut told: Vec<(i64, String, i64)> = Vec::new();

    for id in ids {
        let Some(talk) = state.store.talk_of(user.id, *id)? else {
            failed += 1;
            continue;
        };
        if talk.anchors.iter().any(|anchor| done.contains(&(talk.account_id, anchor.clone()))) {
            continue;
        }
        // We mark it at once: a conversation has one refusal too, however many of its emails
        // were named; otherwise "emails unchanged: 2" about one conversation.
        for anchor in &talk.anchors {
            done.insert((talk.account_id, anchor.clone()));
        }
        if !state.store.may_write(user.id, talk.account_id)? {
            failed += 1;
            continue;
        }
        match who {
            Some(who) => {
                // Assigned to someone who may reply, and where there are
                // at least two such: in a one-person mailbox "take it"
                // means nothing, and there would be nowhere to remove such an assignment
                // from: there is no button there.
                let mates = state.store.teammates(talk.account_id)?;
                let writers = mates.iter().filter(|mate| mate.can_write).count();
                if writers < 2 || !mates.iter().any(|mate| mate.id == who && mate.can_write) {
                    failed += 1;
                    continue;
                }
                let before = state.store.assignment_of(&talk)?.map(|a| a.user_id);
                state.store.assign(&talk, who, user.id)?;
                state.presence.stir(mates.iter().map(|mate| mate.id).filter(|id| *id != user.id));
                // It is worth telling the one who just got the email,
                // and not oneself.
                if who != user.id && before != Some(who) {
                    let subject = state.store.get_message(user.id, *id)?.map(|m| m.subject).unwrap_or_default();
                    told.push((who, subject, *id));
                }
            }
            None => {
                if state.store.unassign(&talk)? {
                    let mates = state.store.teammates(talk.account_id)?;
                    state.presence.stir(mates.iter().map(|mate| mate.id).filter(|id| *id != user.id));
                }
            }
        }
    }

    for (who, subject, id) in told {
        tell(state, who, &subject, "team_push_assigned", id);
    }
    Ok(failed)
}

/// Who the conversations of these emails were assigned to before the action, so it can
/// be undone: the previous person (or nobody) and the emails it
/// concerns.
pub fn assigned_before(state: &AppState, user: &User, ids: &[i64]) -> Vec<(Option<i64>, Vec<i64>)> {
    let mut groups: Vec<(Option<i64>, Vec<i64>)> = Vec::new();
    let mut done: HashSet<(i64, String)> = HashSet::new();
    for id in ids {
        let Ok(Some(talk)) = state.store.talk_of(user.id, *id) else { continue };
        if talk.anchors.iter().any(|anchor| done.contains(&(talk.account_id, anchor.clone()))) {
            continue;
        }
        for anchor in &talk.anchors {
            done.insert((talk.account_id, anchor.clone()));
        }
        let before = state.store.assignment_of(&talk).ok().flatten().map(|a| a.user_id);
        match groups.iter_mut().find(|(who, _)| *who == before) {
            Some((_, list)) => list.push(*id),
            None => groups.push((before, vec![*id])),
        }
    }
    groups
}

/// A notification to one of the team: "an email was assigned to you", "you were called". As a line on
/// the open page, and as a browser notification if the person
/// allowed it; it goes in the background, the action does not wait for it.
fn tell(state: &AppState, user_id: i64, title: &str, word: &'static str, message_id: i64) {
    state.presence.notify(user_id, word, message_id, title.trim());
    let (store, key) = (state.store.clone(), state.key.clone());
    // The words are in the language of the one we tell, not of the one who assigned.
    let lang = store.locale_of(user_id);
    let title = if title.trim().is_empty() {
        crate::i18n::dictionary(lang).get("no_subject").cloned().unwrap_or_default()
    } else {
        title.to_string()
    };
    tokio::spawn(async move {
        crate::worker::tell_user(&store, &key, user_id, lang, &title, word, &format!("/mail?id={message_id}"), &format!("mailrust-team-{message_id}")).await;
    });
}

#[derive(Debug, Deserialize)]
pub struct CommentForm {
    /// Where to return: the same list with the same open email.
    #[serde(default)]
    pub back: String,
    #[serde(default)]
    pub body: String,
    /// Remove the note with this id.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub drop: i64,
}

/// A note in an email's discussion, or its removal.
pub async fn comment(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<CommentForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    // We return to where the person was: to their folder, with their
    // search and with this same email in the panel.
    let place = super::actions::safe_back(&form.back).unwrap_or_else(|| format!("/mail?id={id}"));
    // A refusal travels in the address as a dictionary key, not as words: words from the address
    // are not put on the mail screen: otherwise someone else's link would speak to
    // the person in our voice.
    let back = |told: &str| {
        let join = if place.contains('?') { '&' } else { '?' };
        let tail = if told.is_empty() { String::new() } else { format!("{join}told={told}") };
        Redirect::to(&format!("{place}{tail}")).into_response()
    };
    let talk = match state.store.talk_of(user.id, id) {
        Ok(Some(talk)) => talk,
        _ => return axum::http::StatusCode::NOT_FOUND.into_response(),
    };

    // For the rest of the team the list redraws by itself: the email row has
    // a note counter.
    let stir = |state: &AppState| {
        let mates = state.store.teammates(talk.account_id).unwrap_or_default();
        state.presence.stir(mates.iter().map(|mate| mate.id).filter(|id| *id != user.id));
    };

    if form.drop > 0 {
        let any = state.store.may_manage(user.id, talk.account_id).unwrap_or(false);
        match state.store.drop_comment(&talk, user.id, form.drop, any) {
            Ok(true) => stir(&state),
            Ok(false) => {}
            Err(e) => tracing::warn!("note {} not removed: {e:#}", form.drop),
        }
        return back("");
    }

    let author = name_of(&user);
    if let Err(e) = state.store.add_comment(&talk, user.id, &author, &form.body) {
        let told = e.chain().find_map(|cause| cause.downcast_ref::<crate::i18n::Told>()).map(|told| told.0);
        if told.is_none() {
            tracing::warn!("note on email {id} not saved: {e:#}");
        }
        return back(told.unwrap_or("told_comment_failed"));
    }

    stir(&state);

    // Whom to tell: those mentioned by name (`@olga`) and whoever took the email.
    let mates = state.store.teammates(talk.account_id).unwrap_or_default();
    let subject = state.store.get_message(user.id, id).ok().flatten().map(|m| m.subject).unwrap_or_default();
    let mentioned = mentions_in(&form.body);
    let mut heard: Vec<i64> = Vec::new();
    for mate in &mates {
        if mate.id != user.id && mentioned.contains(&mate.login.to_lowercase()) {
            heard.push(mate.id);
            tell(&state, mate.id, &subject, "team_push_mention", id);
        }
    }
    if let Ok(Some(assignee)) = state.store.assignment_of(&talk) {
        if assignee.user_id != user.id && !heard.contains(&assignee.user_id) {
            tell(&state, assignee.user_id, &subject, "team_push_comment", id);
        }
    }
    back("")
}

/// Names after `@` in a note, lowercased.
fn mentions_in(body: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find('@') {
        // An at sign inside a word is an email address, not a mention.
        let before = rest[..at].chars().next_back();
        let tail = &rest[at + 1..];
        let name: String = tail.chars().take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')).collect();
        let name = name.trim_end_matches(['.', '-']).to_lowercase();
        if !name.is_empty() && before.is_none_or(|c| !c.is_alphanumeric() && c != '.' && c != '_' && c != '-') && !found.contains(&name) {
            found.push(name);
        }
        rest = tail;
    }
    found
}

#[derive(Debug, Deserialize)]
pub struct PresenceForm {
    #[serde(default)]
    pub state: String,
}

/// The editor reports: "I am writing a reply to this email", or "not any more".
/// In reply: who else is writing: the person learns about a second replier without
/// waiting until both send.
pub async fn presence_set(
    State(state): State<AppState>,
    jar: CookieJar,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<PresenceForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(talk)) = state.store.talk_of(user.id, id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    // Only someone who may send from the mailbox can reply; a reader
    // has nothing to announce "I am replying" about.
    if !state.store.may_write(user.id, talk.account_id).unwrap_or(false) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    if form.state == "off" {
        state.presence.clear(&talk, user.id);
    } else {
        state.presence.mark(&talk, user.id, &name_of(&user));
    }
    axum::Json(serde_json::json!({ "ok": true, "replying": state.presence.others(&talk, user.id) })).into_response()
}

/// Who is writing a reply in this conversation now, for whoever is reading it.
pub async fn presence(State(state): State<AppState>, jar: CookieJar, Path(id): Path<i64>) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(talk)) = state.store.talk_of(user.id, id) else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    axum::Json(serde_json::json!({ "ok": true, "replying": state.presence.others(&talk, user.id) })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(anchors: &[&str]) -> Talk {
        Talk { account_id: 7, anchor: anchors[0].to_string(), anchors: anchors.iter().map(|a| a.to_string()).collect() }
    }

    #[test]
    fn a_replier_is_visible_to_others_not_to_themselves_and_disappears_by_itself() {
        let seats = Presence::new();
        let whole = talk(&["a@x.test", "b@x.test"]);
        let second = talk(&["b@x.test", "a@x.test"]);
        assert!(seats.others(&whole, 1).is_empty());

        // Olga is replying to the conversation's second email: visible to everyone who
        // reads any of its emails, except Olga herself.
        seats.mark(&second, 2, "Olga");
        assert_eq!(seats.others(&whole, 1), vec!["Olga"]);
        assert!(seats.others(&whole, 2).is_empty());
        // She took up the first email of the same conversation: she has one place.
        seats.mark(&whole, 2, "Olga");
        assert_eq!(seats.seats.lock().unwrap().values().map(Vec::len).sum::<usize>(), 1);
        // Names go alphabetically, from whichever email one looks: the line on
        // screen does not reshuffle from poll to poll.
        seats.mark(&whole, 3, "Ivan");
        assert_eq!(seats.others(&whole, 1), vec!["Ivan", "Olga"]);
        assert_eq!(seats.others(&second, 1), vec!["Ivan", "Olga"]);
        // Namesakes are two people.
        seats.mark(&second, 4, "Ivan");
        assert_eq!(seats.others(&whole, 1), vec!["Ivan", "Ivan", "Olga"]);
        seats.clear(&whole, 4);
        // In another conversation and in another mailbox they are not visible.
        assert!(seats.others(&talk(&["c@x.test"]), 1).is_empty());
        assert!(seats.others(&Talk { account_id: 8, ..whole.clone() }, 1).is_empty());

        // She closed the reply and disappeared; someone silent disappears by the deadline.
        seats.clear(&second, 2);
        assert_eq!(seats.others(&whole, 1), vec!["Ivan"]);
        seats.mark_until(&whole, 3, "Ivan", now() - 1);
        assert!(seats.others(&whole, 1).is_empty());
        // And memory of the silent ones does not pile up.
        seats.mark(&talk(&["z@x.test"]), 9, "Petr");
        assert_eq!(seats.seats.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_change_within_the_team_is_visible_from_the_same_second_and_only_to_them() {
        let seats = Presence::new();
        let at = now();
        assert!(!seats.stirred_since(2, at - 100), "nothing has changed yet");
        seats.stir([2, 3]);
        assert!(seats.stirred_since(2, at) && seats.stirred_since(3, at - 30));
        assert!(!seats.stirred_since(2, at + 60), "asked after that: nothing new");
        assert!(!seats.stirred_since(1, at - 100), "whoever changed it and outsiders do not count");
    }

    #[test]
    fn what_was_said_to_a_person_waits_for_their_page_and_does_not_double() {
        let seats = Presence::new();
        // The page asks for the first time: the earlier is not addressed to it, it
        // only learns from which number to listen.
        seats.notify(2, "team_push_comment", 7, "Old");
        let (before, heard) = seats.notices_after(2, None);
        assert!(before.is_empty() && heard > 1_600_000_000_000, "the count starts from the clock, not from zero");

        seats.notify(2, "team_push_assigned", 40, "September invoice");
        seats.notify(2, "team_push_mention", 40, "September invoice");
        // Assigned, cancelled, assigned again: one line.
        seats.notify(2, "team_push_assigned", 40, "September invoice");
        seats.notify(3, "team_push_comment", 41, "");
        let (mine, upto) = seats.notices_after(2, Some(heard));
        assert_eq!(mine.iter().map(|n| (n.word, n.message_id, n.subject.as_str())).collect::<Vec<_>>(),
                   vec![("team_push_mention", 40, "September invoice"), ("team_push_assigned", 40, "September invoice")]);
        assert_eq!(upto, heard + 4);
        // What was heard does not come a second time, however many seconds pass.
        assert!(seats.notices_after(2, Some(upto)).0.is_empty());
        // Someone else's is not given out; the third person has their own.
        assert!(seats.notices_after(1, Some(0)).0.is_empty());
        assert_eq!(seats.notices_after(3, Some(heard)).0.len(), 1);
        // The person's language: the first visit and every change are worth recording.
        assert!(seats.speaks(2, "ru") && !seats.speaks(2, "ru") && seats.speaks(2, "en") && seats.speaks(3, "en"));
        // Stale lines are not given out and are swept away when the next one is said.
        seats.notices.lock().unwrap().by_user.get_mut(&2).unwrap().iter_mut().for_each(|n| n.at = now() - NOTICE_TTL - 1);
        assert!(seats.notices_after(2, Some(0)).0.is_empty());
        seats.notify(3, "team_push_mention", 41, "");
        assert!(!seats.notices.lock().unwrap().by_user.contains_key(&2));
    }

    #[test]
    fn a_mention_by_name_differs_from_an_email_address() {
        assert_eq!(mentions_in("@olga take a look, and @Ivan_P too. @olga!"), vec!["olga", "ivan_p"]);
        assert_eq!(mentions_in("write to olga@partner.test, not to me"), Vec::<String>::new());
        assert_eq!(mentions_in("(@derek) @ @. end@"), vec!["derek"]);
        assert_eq!(mentions_in("@sotrudnik."), vec!["sotrudnik"]);
        assert!(mentions_in("").is_empty());
    }
}
