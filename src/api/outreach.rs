// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! The outreach screen: campaigns, the email chain, recipients, the stop list, and
//! the unsubscribe page the recipient sees.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::CookieJar;

use serde::Deserialize;

use super::{AppState, LangQuery, asset_version, current_user, page_context, render_error, resolve_locale, urlencode};
use crate::store::outreach::{Added, Campaign, CampaignEdit, Prospect, Rights, Step, COMPANY_RULES, GOALS, LATER_DAYS, LOST_WHY, MAX_LATER_DAYS, SEND_IF, SHARE_LEVELS, STEP_KINDS};
use crate::store::users::User;

/// How many recipients per page in one showing.
const PAGE: i64 = 100;

#[derive(Deserialize, Default)]
pub struct OutreachQuery {
    #[serde(default)]
    pub lang: Option<String>,
    /// Which campaign is open.
    #[serde(default, deserialize_with = "super::maybe")]
    pub id: Option<i64>,
    /// What did not work in the last action. The reason travelled in the address
    /// before too, but the page did not read it: the refusal looked like "I pressed, and
    /// nothing happened".
    #[serde(default)]
    pub failed: Option<String>,
    /// What worked, also in words: "120 added, 4 on the stop list".
    #[serde(default)]
    pub saved: Option<String>,
    /// Which recipients to show: `hold`, `replied`, `writing`, `waiting`,
    /// `lost`; empty means all.
    #[serde(default)]
    pub show: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
    /// How many times "show more" was pressed.
    #[serde(default, deserialize_with = "super::maybe")]
    pub more: Option<i64>,
    /// Search in the stop list.
    #[serde(default)]
    pub stop: Option<String>,
}

pub async fn page(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<OutreachQuery>,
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

/// Zones to choose from, from west to east. Not all four hundred from the database:
/// people choose the recipients' zone, and they live in two dozen places.
const ZONES: &[&str] = &[
    "Pacific/Honolulu",
    "America/Anchorage",
    "America/Los_Angeles",
    "America/Denver",
    "America/Chicago",
    "America/New_York",
    "America/Sao_Paulo",
    "Europe/London",
    "Europe/Berlin",
    "Europe/Kyiv",
    "Europe/Istanbul",
    "Europe/Moscow",
    "Asia/Dubai",
    "Asia/Yekaterinburg",
    "Asia/Kolkata",
    "Asia/Almaty",
    "Asia/Novosibirsk",
    "Asia/Bangkok",
    "Asia/Shanghai",
    "Asia/Tokyo",
    "Australia/Sydney",
    "Pacific/Auckland",
];

/// A zone label: the offset from Greenwich now and the name: "UTC+3 · Europe/Moscow".
fn zone_label(name: &str) -> String {
    use chrono::Offset;
    let Some(zone) = crate::when::parse_zone(name) else {
        return name.to_string();
    };
    let seconds = chrono::Utc::now().with_timezone(&zone).offset().fix().local_minus_utc();
    let (sign, minutes) = if seconds < 0 { ('−', -seconds / 60) } else { ('+', seconds / 60) };
    let offset = if minutes % 60 == 0 {
        format!("UTC{sign}{}", minutes / 60)
    } else {
        format!("UTC{sign}{}:{:02}", minutes / 60, minutes % 60)
    };
    format!("{offset} · {}", name.replace('_', " "))
}

/// Zones to choose from: the usual ones and, if a custom one is named and it is not among them,
/// that one too. First goes "as on the server" (an empty value).
pub(super) fn zones(own: &str) -> Vec<minijinja::Value> {
    let mut names: Vec<&str> = ZONES.to_vec();
    if !own.is_empty() && !names.contains(&own) && crate::when::parse_zone(own).is_some() {
        names.push(own);
    }
    std::iter::once(minijinja::context! { value => "", label => crate::i18n::word("outreach_zone_server") })
        .chain(names.into_iter().map(|name| minijinja::context! { value => name, label => zone_label(name) }))
        .collect()
}

/// Why a campaign stopped by itself, in words. The database holds a code with numbers:
/// `bounces:4:30` means four bounces out of the last thirty emails.
fn halt_text(why: &str, dict: &std::collections::HashMap<String, String>) -> String {
    let mut parts = why.split(':');
    match parts.next() {
        Some("bounces") => dict
            .get("outreach_halted_bounces")
            .cloned()
            .unwrap_or_default()
            .replace("{bad}", parts.next().unwrap_or("?"))
            .replace("{sent}", parts.next().unwrap_or("?")),
        // Hosting mode: the host turned Business off for this mailbox.
        Some("business") => dict.get("outreach_halted_business").cloned().unwrap_or_default(),
        // Hosting mode: the host's server no longer takes the mailbox password.
        Some("mailbox") => dict.get("outreach_halted_mailbox").cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

fn build(
    state: &AppState,
    user: &User,
    ctx: &super::PageContext,
    query: &OutreachQuery,
) -> anyhow::Result<String> {
    let store = &state.store;
    let cold = crate::license::cold(store);
    // One's own campaigns and those the person was let into.
    let seen = store.campaigns_for(user.id)?;
    let campaigns: Vec<Campaign> = seen.iter().map(|seen| seen.campaign.clone()).collect();

    // The open one is either the requested campaign or the first: an empty screen with
    // a one-line list is an extra click.
    let current = query
        .id
        .and_then(|id| campaigns.iter().find(|c| c.id == id))
        .or_else(|| campaigns.first())
        .cloned();
    // Whose it is and what is allowed in it: the owner, managing recipients, or only viewing.
    let mine = current.as_ref().and_then(|c| seen.iter().find(|seen| seen.campaign.id == c.id));
    let role = mine.map(|seen| seen.role).unwrap_or(Rights::Owner);
    let owner_name = mine.map(|seen| seen.owner.clone()).unwrap_or_default();

    let show = query.show.clone().unwrap_or_default();
    let search = query.q.clone().unwrap_or_default();
    let limit = PAGE * (1 + query.more.unwrap_or(0).clamp(0, 50));

    let mut report = minijinja::context! {};
    let mut steps: Vec<minijinja::Value> = Vec::new();
    let mut comeback = minijinja::context! {};
    let mut later_days = LATER_DAYS;
    let mut checks: Vec<minijinja::Value> = Vec::new();
    let mut checks_bad = 0usize;
    let mut ready_chain = false;
    let mut prospects: Vec<minijinja::Value> = Vec::new();
    let mut stats = minijinja::context! {};
    let mut target_domain = String::new();
    let (mut found, mut step_count) = (0i64, 0usize);

    if let Some(c) = &current {
        let r = store.campaign_report(c.id)?;
        let chain = store.campaign_steps(c.id)?;
        // How many emails the chain really has: empty ones do not leave.
        step_count = crate::outreach::chain(chain.clone()).len();

        // The reply share by step: not everyone gets the third email, and
        // comparing "ten replies to the first" with "two to the third"
        // without a denominator is pointless.
        let lines: Vec<minijinja::Value> = r
            .steps
            .iter()
            // An empty email at the end of the chain does not leave, and it does not
            // deserve a row in the report while there is nothing to count for it.
            .filter(|line| line.sent > 0 || line.step as usize <= step_count)
            // A step done by the person sends no emails: in the "which
            // email works" table it has nothing to show.
            .filter(|line| line.sent > 0 || !chain.iter().any(|s| s.position == line.step && s.manual()))
            .map(|line| {
                let rate = |replied: i64, sent: i64| if sent > 0 { replied * 100 / sent } else { 0 };
                let (sent_a, replied_a) = (line.sent - line.sent_b, line.replied - line.replied_b);
                minijinja::context! {
                    step => line.step,
                    sent => line.sent,
                    bounced => line.bounced,
                    replies => line.replied,
                    rate => rate(line.replied, line.sent),
                    // Comparing versions only where the second one left.
                    split => line.sent_b > 0,
                    sent_a => sent_a,
                    replies_a => replied_a,
                    rate_a => rate(replied_a, sent_a),
                    sent_b => line.sent_b,
                    replies_b => line.replied_b,
                    rate_b => rate(line.replied_b, line.sent_b),
                }
            })
            .collect();

        report = minijinja::context! {
            deals => r.deals,
            spent => r.spent,
            spent_live => r.spent_live,
            avg_price => r.avg_price,
            live_links => r.live_links,
            dead_links => r.dead_links,
            days_to_reply => r.days_to_reply,
            steps => lines,
            has_money => r.spent > 0,
            sent => r.sent,
            bounced => r.bounced,
            bounce_rate => if r.sent > 0 { r.bounced * 100 / r.sent } else { 0 },
            unsubscribed => r.unsubscribed,
            open_rate => if r.sent > 0 { r.opened * 100 / r.sent } else { 0 },
            click_rate => if r.sent > 0 { r.clicked * 100 / r.sent } else { 0 },
        };

        steps = chain
            .iter()
            .map(|s| {
                minijinja::context! {
                    position => s.position,
                    delay_days => s.delay_days,
                    subject => s.subject,
                    body => s.body,
                    same_thread => s.same_thread,
                    subject_b => s.subject_b,
                    body_b => s.body_b,
                    send_if => s.send_if,
                    // An email, or a manual task: a call, a message, something else.
                    kind => s.kind,
                    manual => s.manual(),
                    // The condition looks at opens or clicks, while the campaign does not count them:
                    // "did not open" is then true for everyone, "opened" for nobody.
                    blind => (s.send_if.contains("opened") && !c.track_opens) || (s.send_if.contains("clicked") && !c.track_clicks),
                    has_b => s.has_b(),
                    last => s.position as usize == chain.len(),
                }
            })
            .collect();

        // The check before launch: what in the chain will keep emails from leaving or
        // from being replied to.
        let remarks = findings(store, c, &ctx.dict)?;
        checks_bad = remarks.iter().filter(|(bad, _)| *bad).count();
        checks = remarks.into_iter().map(|(bad, text)| minijinja::context! { bad => bad, text => text }).collect();
        // A ready chain for the campaign's goal, if the goal has one.
        ready_chain = ctx.dict.contains_key(&format!("chain_{}_1_body", if c.goal.is_empty() { "plain" } else { &c.goal }));

        // The comeback email, for those who answered "not now". In a campaign where
        // it was not created, the form stands empty and does nothing.
        let back = store.comeback_step(c.id)?;
        later_days = back.as_ref().map(|s| s.delay_days).filter(|days| *days > 0).unwrap_or(LATER_DAYS);
        comeback = minijinja::context! {
            position => 0,
            delay_days => back.as_ref().map(|s| s.delay_days).unwrap_or(0),
            subject => back.as_ref().map(|s| s.subject.clone()).unwrap_or_default(),
            body => back.as_ref().map(|s| s.body.clone()).unwrap_or_default(),
            same_thread => back.as_ref().is_none_or(|s| s.same_thread),
            subject_b => back.as_ref().map(|s| s.subject_b.clone()).unwrap_or_default(),
            body_b => back.as_ref().map(|s| s.body_b.clone()).unwrap_or_default(),
            has_b => back.as_ref().is_some_and(Step::has_b),
        };

        // Companies with several recipients: each card shows
        // colleagues, and with the "in turn" rule, whom they wait behind.
        let companies = store.companies_of(c.id)?;
        let label_of = |p: &Prospect| if p.name.trim().is_empty() { p.email.clone() } else { p.name.clone() };
        let listed = store.list_prospects(c.id, &show, &search, limit)?;
        found = store.count_prospects(c.id, &show, &search)?;
        let ids: Vec<i64> = listed.iter().map(|p| p.id).collect();
        let mut journal = store.events_of(&ids, 8)?;

        prospects = listed
            .into_iter()
            .map(|p| {
                let events: Vec<minijinja::Value> = journal
                    .remove(&p.id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|event| {
                        // Who did it, if not the viewer: in a shared
                        // campaign several people manage recipients.
                        let by = if event.by_id == Some(user.id) { String::new() } else { event.by.clone() };
                        // In the log the comeback time lies as a number: it has its own
                        // words in each language.
                        let detail = match event.kind.as_str() {
                            "later" => event.detail.parse::<i64>().map(|at| crate::when::date_short(at, &ctx.dict)).unwrap_or(event.detail),
                            // The email waits because of the frequency cap: until which day.
                            "capped" => event.detail.parse::<i64>().map(|at| crate::when::date_short(at, &ctx.dict)).unwrap_or(event.detail),
                            // The meeting they booked: by day and hour.
                            "booked" | "unbooked" => event.detail.parse::<i64>().map(|at| crate::when::soon(at, &ctx.dict)).unwrap_or(event.detail),
                            _ => event.detail,
                        };
                        minijinja::context! {
                            kind => event.kind,
                            detail => detail,
                            by => by,
                            when => crate::when::brief(event.at, &ctx.dict),
                        }
                    })
                    .collect();
                let fields = crate::outreach::fields_text(&p.fields());
                // The recipient's own zone: where it is known from and what time it is for them now.
                let zone = crate::outreach::own_zone(c, &p);
                // The step they wait for from the person: of which kind and what to say there.
                let pending = (p.status == "hold" && p.why == "task").then(|| chain.iter().find(|s| s.position == p.step_done + 1)).flatten();
                let mates: Vec<&Prospect> = companies.get(&p.company.to_lowercase()).map(|all| all.iter().filter(|mate| mate.id != p.id).collect()).unwrap_or_default();
                // Whom they wait behind: in an "in turn" company the email does not go while
                // there is another one in progress, already started or standing earlier in the list.
                let ahead = (c.company_rule == "queue" && p.status == "ready" && p.step_done == 0)
                    .then(|| {
                        mates.iter().find(|mate| {
                            (mate.step_done > 0 || mate.id < p.id) && matches!(mate.status.as_str(), "ready" | "writing" | "later" | "hold" | "replied" | "agreed" | "placed")
                        })
                    })
                    .flatten()
                    .map(|mate| label_of(mate))
                    .unwrap_or_default();
                minijinja::context! {
                    id => p.id,
                    mates => mates.iter().map(|mate| minijinja::context! {
                        id => mate.id,
                        label => label_of(mate),
                        status => mate.status.clone(),
                    }).collect::<Vec<_>>(),
                    queued_behind => ahead,
                    domain => p.domain,
                    email => p.email,
                    name => p.name,
                    status => p.status,
                    why => p.why,
                    step_done => p.step_done,
                    next_at => p.next_at.map(|at| crate::when::soon(at, &ctx.dict)).unwrap_or_default(),
                    placement_url => p.placement_url,
                    // The placement page becomes a link only if it
                    // really is a page address: the field is filled in by a person, and
                    // `javascript:` in it must not execute on a click.
                    placement_link => (p.placement_url.starts_with("https://") || p.placement_url.starts_with("http://")),
                    link_ok => p.link_ok,
                    link_rel => p.link_rel,
                    link_anchor => p.link_anchor,
                    checked => p.link_checked_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    price => p.price,
                    note => p.note,
                    opener => p.opener,
                    fields => fields,
                    reply_kind => p.reply_kind,
                    reply_brief => p.reply_brief,
                    reply_id => p.reply_id,
                    reply_when => p.reply_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    // The funnel position and the deal amount, for campaigns where they are kept.
                    stage => p.stage,
                    stage_name => c.stage_name(p.stage).unwrap_or_default(),
                    value => p.value,
                    value_text => if p.value > 0 { money(p.value, &c.currency, ctx.locale) } else { String::new() },
                    // Since which day they are at this stage, and when the conversation ended.
                    stage_when => p.stage_at.filter(|_| p.stage > 0).map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    closed_when => p.closed_at.map(|at| crate::when::brief(at, &ctx.dict)).unwrap_or_default(),
                    // People enter the funnel after a reply: before it there is nothing to assign a stage from.
                    staged => !c.stages.is_empty() && matches!(p.status.as_str(), "replied" | "agreed" | "placed" | "lost" | "later"),
                    // "Not now": whether they can be postponed, until which day they are
                    // postponed, and whether they are waiting for a reply to the comeback email.
                    zone_name => zone.map(|(zone, _)| zone.name().replace('_', " ")).unwrap_or_default(),
                    zone_from => zone.map(|(_, from)| from.key()).unwrap_or_default(),
                    zone_clock => zone.map(|(zone, _)| chrono::Utc::now().with_timezone(&zone).format("%H:%M").to_string()).unwrap_or_default(),
                    later_ok => may_later(&p),
                    // Waiting for a step the person does: which one exactly.
                    task_kind => pending.map(|s| s.kind.clone()).unwrap_or_default(),
                    task_note => pending.map(|s| crate::outreach::hand_note(c, s, &p)).unwrap_or_default(),
                    // They may have replied not by email: by phone, in a messenger:
                    // this can be recorded for someone who was written to and has not replied yet.
                    reply_ok => may_reply(&p),
                    later_until => p.next_at.filter(|_| p.status == "later").map(|at| crate::when::date_short(at, &ctx.dict)).unwrap_or_default(),
                    came_back => p.status == "writing" && p.why == "comeback",
                    // There is an address, but it is not checked yet: too early to write.
                    checking => p.status == "ready" && p.checked_at.is_none(),
                    thread_url => format!("/mail?q={}", urlencode(&p.email)),
                    // Emails still go to them, or may go again.
                    active => matches!(p.status.as_str(), "new" | "ready" | "writing"),
                    events => events,
                }
            })
            .collect();

        let raw = store.campaign_stats(c.id)?;
        let count = |key: &str| raw.iter().find(|(s, _)| s == key).map(|(_, n)| *n).unwrap_or(0);

        // The ratio is counted against those actually written to: recipients without
        // an address in the denominator would understate any funnel.
        let written = r.steps.first().map(|first| first.sent).unwrap_or(0).max(
            count("writing") + count("later") + count("replied") + count("agreed") + count("placed"),
        );
        let replied = count("replied") + count("agreed") + count("placed");
        let total: i64 = raw.iter().map(|(_, n)| *n).sum();

        stats = minijinja::context! {
            new => count("new"),
            ready => count("ready"),
            writing => count("writing"),
            replied => count("replied"),
            agreed => count("agreed"),
            placed => count("placed"),
            lost => count("lost"),
            hold => count("hold"),
            later => count("later"),
            total => total,
            waiting => count("new") + count("ready"),
            answered => replied,
            written => written,
            // "Not now" is a reply too: postponing a recipient does not lower
            // the reply share.
            reply_rate => if written > 0 { (replied + count("later")) * 100 / written } else { 0 },
            place_rate => if written > 0 { count("placed") * 100 / written } else { 0 },
            sent_today => store.campaign_sent_today(c.id)?,
            allowance => crate::outreach::allowance(c, chrono::Utc::now().timestamp()),
        };

        target_domain = crate::store::outreach::clean_domain(&c.target_url);
    }

    let accounts = store.list_accounts(user.id)?;
    let boxes: Vec<minijinja::Value> = accounts
        .iter()
        // Writing is possible only from a mailbox with the right to send.
        .filter(|a| store.may_write(user.id, a.id).unwrap_or(false))
        .map(|a| {
            let picked = current
                .as_ref()
                .map(|c| c.from_accounts.contains(&a.id))
                .unwrap_or(false);
            minijinja::context! {
                id => a.id,
                label => a.label.clone(),
                email => a.email.clone(),
                tone => super::shell::tone_of(a.id),
                picked => picked,
                sent_today => store.sent_today(a.id).unwrap_or(0),
            }
        })
        .collect();

    // Zones: "as on the server", the usual ones and, if the campaign has its own, that one.
    let zones = zones(&current.as_ref().map(|c| c.timezone.clone()).unwrap_or_default());

    let stop_query = query.stop.clone().unwrap_or_default();
    let stops: Vec<minijinja::Value> = store
        .list_suppressions(user.id, &stop_query, 100)?
        .into_iter()
        .map(|stop| {
            minijinja::context! {
                id => stop.id,
                target => stop.target,
                reason => stop.reason,
                note => stop.note,
                when => crate::when::brief(stop.at, &ctx.dict),
            }
        })
        .collect();

    let assistant = store.assistant(user.id).ok().flatten().is_some();

    // The address of this same page without "show more", for filter links.
    let base = |show: &str| {
        let mut url = format!("/outreach?id={}", current.as_ref().map(|c| c.id).unwrap_or(0));
        if !show.is_empty() {
            url.push_str(&format!("&show={show}"));
        }
        if !search.is_empty() {
            url.push_str(&format!("&q={}", urlencode(&search)));
        }
        url
    };

    // The funnel: a number per stage: how many recipients are at it and for what
    // amount. In progress are the open stages, won is the last one.
    let mut funnel: Vec<minijinja::Value> = Vec::new();
    let (mut in_work, mut won) = (0i64, 0i64);
    if let Some(c) = &current {
        let counts = store.stage_counts(c.id)?;
        for (index, name) in c.stages.iter().enumerate() {
            let n = index as i64 + 1;
            let last = index + 1 == c.stages.len();
            let (count, sum) = counts.iter().find(|(stage, _, _)| *stage == n).map(|(_, count, sum)| (*count, *sum)).unwrap_or((0, 0));
            if last {
                won += sum;
            } else {
                in_work += sum;
            }
            funnel.push(minijinja::context! {
                n => n,
                name => name,
                count => count,
                sum => if sum > 0 { money(sum, &c.currency, ctx.locale) } else { String::new() },
                won => last,
                url => base(&format!("stage{n}")),
                on => show == format!("stage{n}"),
            });
        }
    }
    let word = |key: &str| ctx.dict.get(key).cloned().unwrap_or_default();

    let template = state.templates.get_template("outreach.html")?;
    Ok(template.render(minijinja::context! {
        t => ctx.dict.clone(),
        locale => ctx.locale,
        locales => ctx.locales.clone(),
        asset_version => asset_version(),
        look => ctx.look,
        shell => super::shell::build(state, user, ctx, "outreach"),
        failed => query.failed.clone().unwrap_or_default(),
        saved => query.saved.clone().unwrap_or_default(),
        funnel => funnel,
        // The funnel's money: what is in progress and what is already won.
        money_in_work => current.as_ref().filter(|_| in_work > 0).map(|c| money(in_work, &c.currency, ctx.locale)).unwrap_or_default(),
        money_won => current.as_ref().filter(|_| won > 0).map(|c| money(won, &c.currency, ctx.locale)).unwrap_or_default(),
        // Without the cold module: no goals for writing to strangers, one sending
        // mailbox, no ramp-up and no AI opener; a list needs its source.
        cold => cold,
        goals => GOALS
            .iter()
            .filter(|goal| cold || !COLD_GOALS.contains(goal))
            .map(|goal| minijinja::context! { value => goal, label => word(&format!("goal_{goal}")) })
            .collect::<Vec<_>>(),
        sources => SOURCES.iter().map(|source| minijinja::context! { value => source, label => word(&format!("outreach_source_{source}")) }).collect::<Vec<_>>(),
        step_kinds => STEP_KINDS.iter().map(|kind| minijinja::context! {
            value => kind,
            label => word(&format!("outreach_kind_{}", if kind.is_empty() { "letter" } else { kind })),
        }).collect::<Vec<_>>(),
        send_ifs => SEND_IF.iter().map(|when| minijinja::context! {
            value => when,
            label => word(&format!("outreach_if_{}", if when.is_empty() { "all" } else { when })),
        }).collect::<Vec<_>>(),
        company_rules => COMPANY_RULES.iter().map(|rule| minijinja::context! {
            value => rule,
            label => word(&format!("outreach_company_{}", if rule.is_empty() { "each" } else { rule })),
        }).collect::<Vec<_>>(),
        // The person's booking pages, to choose "where {{meeting}} leads".
        booking_pages => std::iter::once(minijinja::context! { value => 0, label => word("outreach_booking_none") })
            .chain(store.booking_pages(user.id)?.into_iter().map(|page| minijinja::context! {
                value => page.id,
                label => if page.active { page.title.clone() } else { format!("{} · {}", page.title, word("meet_off")) },
            }))
            .collect::<Vec<_>>(),
        lost_whys => LOST_WHY.iter().map(|why| minijinja::context! { value => why, label => word(&format!("outreach_why_{why}")) }).collect::<Vec<_>>(),

        campaigns => seen.iter().map(|seen| minijinja::context! {
            id => seen.campaign.id,
            name => seen.campaign.name.clone(),
            status => seen.campaign.status.clone(),
            current => current.as_ref().map(|cur| cur.id == seen.campaign.id).unwrap_or(false),
            // Someone else's campaign the person was let into, with the owner's name.
            owner => if seen.role == Rights::Owner { String::new() } else { seen.owner.clone() },
        }).collect::<Vec<_>>(),
        // What the person may do in the open campaign, and whose it is.
        role => role.key(),
        owner_name => owner_name,
        // A recipient's emails open only for whoever has access to the campaign's mailbox.
        can_mail => current.as_ref().is_some_and(|c| role == Rights::Owner || c.from_accounts.iter().any(|id| store.access_level(user.id, *id).ok().flatten().is_some())),
        // The campaign team and those who can still be invited, for the owner.
        team => match (&current, role) {
            (Some(c), Rights::Owner) => store.campaign_team(c.id)?.into_iter().map(|mate| minijinja::context! {
                id => mate.user_id,
                login => mate.login,
                level => mate.level,
            }).collect::<Vec<_>>(),
            _ => Vec::new(),
        },
        outsiders => match (&current, role) {
            (Some(c), Rights::Owner) => {
                let inside: Vec<i64> = store.campaign_team(c.id)?.iter().map(|mate| mate.user_id).collect();
                store.people_for(user)?.into_iter().filter(|u| u.is_active && u.id != user.id && !inside.contains(&u.id)).map(|u| minijinja::context! {
                    id => u.id,
                    login => u.login,
                }).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        },
        share_levels => SHARE_LEVELS.iter().map(|level| minijinja::context! { value => level, label => word(&format!("outreach_share_{level}")) }).collect::<Vec<_>>(),
        // What starts the campaign by itself: the owner's own newsletter lists.
        start_lists => match (&current, role) {
            (Some(_), Rights::Owner) => store.lists_of(user.id)?.into_iter().map(|list| minijinja::context! { value => list.id.to_string(), label => list.name }).collect::<Vec<_>>(),
            _ => Vec::new(),
        },
        start_kinds => crate::store::outreach::START_KINDS.iter().map(|kind| minijinja::context! { value => kind, label => word(&format!("outreach_start_{kind}")) }).collect::<Vec<_>>(),
        starts => match (&current, role) {
            (Some(c), Rights::Owner) => {
                let names: std::collections::HashMap<i64, String> = store.lists_of(user.id)?.into_iter().map(|list| (list.id, list.name)).collect();
                store.campaign_starts(c.id)?.into_iter().map(|start| minijinja::context! {
                    id => start.id,
                    list => names.get(&start.list_id).cloned().unwrap_or_default(),
                    kind => word(&format!("outreach_start_{}", start.kind)),
                    value => start.value,
                }).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        },

        campaign => current.as_ref().map(|c| minijinja::context! {
            id => c.id,
            name => c.name.clone(),
            target_url => c.target_url.clone(),
            status => c.status.clone(),
            running => c.running(),
            links => c.links(),
            daily_limit => c.daily_limit,
            per_account_limit => c.per_account_limit,
            send_from_hour => c.send_from_hour,
            send_to_hour => c.send_to_hour,
            skip_weekend => c.skip_weekend,
            pace_seconds => c.pace_seconds,
            timezone => c.timezone.clone(),
            footer => c.footer.clone(),
            unsubscribe => c.unsubscribe,
            signature => c.signature,
            verify => c.verify,
            skip_known => c.skip_known,
            bounce_stop => c.bounce_stop,
            ramp => c.ramp,
            ai_opener => c.ai_opener,
            ai_sort => c.ai_sort,
            track_opens => c.track_opens,
            track_clicks => c.track_clicks,
            halted => halt_text(&c.paused_why, &ctx.dict),
            goal => if c.goal.is_empty() { "plain".to_string() } else { c.goal.clone() },
            goal_label => word(&format!("goal_{}", if c.goal.is_empty() { "plain" } else { &c.goal })),
            stages => c.stages.clone(),
            stages_text => c.stages.join("\n"),
            currency => c.currency.clone(),
            company_rule => c.company_rule.clone(),
            booking_page => c.booking_page,
            local_time => c.local_time,
        }),

        target_domain => target_domain,
        steps => steps,
        checks_bad => checks_bad,
        checks => checks,
        ready_chain => ready_chain,
        comeback => comeback,
        later_days => later_days,
        max_later_days => MAX_LATER_DAYS,
        step_count => step_count,
        max_steps => crate::store::outreach::MAX_STEPS,
        prospects => prospects,
        found => found,
        shown => limit.min(found),
        more_url => (found > limit).then(|| format!("{}&more={}", base(&show), query.more.unwrap_or(0) + 1)),
        show => show.clone(),
        search => search.clone(),
        show_urls => minijinja::context! {
            all => base(""),
            hold => base("hold"),
            replied => base("replied"),
            writing => base("writing"),
            later => base("later"),
            waiting => base("waiting"),
            lost => base("lost"),
        },
        stats => stats,
        report => report,
        boxes => boxes,
        zones => zones,
        assistant => assistant,
        stops => stops,
        stop_count => store.count_suppressions(user.id)?,
        gap_days => store.contact_gap(user.id),
        gap_max => crate::store::outreach::GAP_MAX,
        stop_query => stop_query,
    })?)
}

/// Where to return after an action: the same campaign, the same filter.
fn back(id: i64, note: &str, text: &str) -> Response {
    let mut url = format!("/outreach?id={id}");
    if !text.is_empty() {
        url.push_str(&format!("&{note}={}", urlencode(text)));
    }
    Redirect::to(&url).into_response()
}

// ── Campaign ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CampaignForm {
    pub action: String,
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub target_url: String,
    #[serde(default)]
    pub kind: String,
    /// What the campaign aims at; see `GOALS`. Empty means as before, by `kind`.
    #[serde(default)]
    pub goal: String,
    /// The funnel stages, one per line.
    #[serde(default)]
    pub stages: String,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub account: Vec<i64>,
    // Numbers from input fields: an erased field comes as an empty string, and
    // a strict parse answered the whole form with a refusal without a single word.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub daily_limit: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub per_account_limit: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub send_from_hour: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub send_to_hour: i64,
    #[serde(default)]
    pub skip_weekend: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub pace_seconds: i64,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub footer: String,
    #[serde(default)]
    pub unsubscribe: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub verify: Option<String>,
    #[serde(default)]
    pub skip_known: Option<String>,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub bounce_stop: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub ramp: i64,
    #[serde(default)]
    pub ai_opener: Option<String>,
    #[serde(default)]
    pub ai_sort: Option<String>,
    #[serde(default)]
    pub track_opens: Option<String>,
    #[serde(default)]
    pub track_clicks: Option<String>,
    /// How to write to a company with several recipients; see `COMPANY_RULES`.
    #[serde(default)]
    pub company_rule: String,
    /// The meeting booking page for `{{meeting}}`; zero means none.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub booking_page: i64,
    /// Find out the recipient's zone ourselves and write in their hours.
    #[serde(default)]
    pub local_time: Option<String>,
    /// Whom to let into the campaign or whose access to take away, and with which rights.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub user_id: i64,
    #[serde(default)]
    pub level: String,
    /// A start of the campaign: which list, on what, with which tag or link part;
    /// or which start to remove.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub start_list: i64,
    #[serde(default)]
    pub start_kind: String,
    #[serde(default)]
    pub start_value: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub start_id: i64,
}

pub async fn campaign_action(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum_extra::extract::Form(form): axum_extra::extract::Form<CampaignForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    let mut open = form.id;

    let result = match form.action.as_str() {
        "create" => {
            // A campaign speaks the language of whoever created it and counts hours
            // in their zone, until they choose another.
            let locale = resolve_locale(&jar, &headers, &LangQuery::default());
            let zone = jar
                .get(crate::when::ZONE_COOKIE)
                .map(|cookie| cookie.value().to_string())
                .filter(|name| crate::when::parse_zone(name).is_some())
                .unwrap_or_default();
            // The goal also names the campaign kind: for links, one; everything else is
            // correspondence with its own funnel. A form without a goal is the old one: by kind.
            let cold = crate::license::cold(&state.store);
            let goal = match form.goal.as_str() {
                "" if form.kind == "plain" => "plain",
                "" if cold => "links",
                "" => "sales",
                goal if COLD_GOALS.contains(&goal) && !cold => "sales",
                goal if GOALS.contains(&goal) => goal,
                _ => "plain",
            };
            state
                .store
                .create_campaign(
                    user.id,
                    &form.name,
                    &form.target_url,
                    if goal == "links" { "links" } else { "plain" },
                    locale,
                    &zone,
                    &crate::i18n::word("outreach_footer_default"),
                )
                .and_then(|id| {
                    open = id;
                    // The stages are those accepted for this goal, in the campaign's language;
                    // the person will rename them to suit.
                    state.store.set_campaign_goal(user.id, id, goal, &default_stages(goal, locale))?;
                    // A goal is named: the chain is ready at once: empty emails
                    // are a form, not a tool. The places for one's own words in it
                    // are marked, and the campaign will not launch with them.
                    if !form.goal.is_empty() {
                        fill_chain(&state.store, id, goal, locale)?;
                    }
                    Ok(())
                })
        }

        // The funnel: its own stages and the currency deals are counted in.
        "funnel" => {
            let stages: Vec<String> = form.stages.lines().map(str::to_string).collect();
            state.store.set_campaign_funnel(user.id, form.id, &stages, &form.currency)
        }

        "save" => save_campaign(&state, &user, &form),

        // Launch is the only irreversible action here: after it
        // emails will start going to live people. So we check that there is
        // something to write with and someone to write to.
        "start" => match ready_to_start(&state, user.id, form.id) {
            Ok(()) => {
                // Trouble in the chain: with it emails will not leave at all or will leave
                // in a form better not sent. We name the first one; the rest
                // stand on the campaign screen.
                let locale = resolve_locale(&jar, &headers, &LangQuery::default());
                let dict = crate::i18n::dictionary(locale);
                let stop = state.store.get_campaign(user.id, form.id).ok().flatten().and_then(|campaign| {
                    findings(&state.store, &campaign, &dict).ok()?.into_iter().find(|(bad, _)| *bad).map(|(_, text)| text)
                });
                if let Some(text) = stop {
                    return back(form.id, "failed", &format!("{} {text}", dict.get("precheck_stop").cloned().unwrap_or_default()));
                }
                let started = state.store.set_campaign_status(user.id, form.id, "running");
                if started.is_ok() {
                    let name = state.store.campaign(form.id).ok().flatten().map(|c| c.name).unwrap_or_default();
                    crate::audit::note(&state.store, Some(&user), "campaign_started", &name, "");
                }
                // We launch, but we mention domain issues right away: emails
                // from a blacklisted domain will only make its trouble worse.
                if started.is_ok() {
                    if let Some(warning) = domain_warning(&state, user.id, form.id) {
                        return back(form.id, "failed", &warning);
                    }
                }
                started
            }
            Err(e) => Err(e),
        },

        "pause" => state.store.set_campaign_status(user.id, form.id, "paused").inspect(|()| {
            let name = state.store.campaign(form.id).ok().flatten().map(|c| c.name).unwrap_or_default();
            crate::audit::note(&state.store, Some(&user), "campaign_stopped", &name, "");
        }),
        "delete" => state.store.delete_campaign(user.id, form.id).map(|_| open = 0),
        // The team: let a person into the campaign, or take access away.
        // Only the owner hands it out: the storage itself checks this.
        "share" => state.store.share_campaign(user.id, form.id, form.user_id, &form.level).inspect(|()| {
            let name = state.store.campaign(form.id).ok().flatten().map(|c| c.name).unwrap_or_default();
            crate::audit::note(&state.store, Some(&user), "campaign_shared", &name, &form.level);
        }),
        "unshare" => state.store.unshare_campaign(user.id, form.id, form.user_id).map(|_| ()),
        // What starts the campaign by itself: only the owner sets it, and only on
        // their own lists (the storage checks the list).
        "start_add" | "start_drop" => match state.store.get_campaign(user.id, form.id) {
            Ok(Some(campaign)) if form.action == "start_add" => state
                .store
                .add_campaign_start(&campaign, form.start_list, form.start_kind.trim(), &form.start_value)
                .and_then(|added| if added || form.start_kind == "joined" { Ok(()) } else { Err(anyhow::anyhow!(crate::i18n::told("told_start_value"))) }),
            Ok(Some(campaign)) => state.store.drop_campaign_start(campaign.id, form.start_id).map(|_| ()),
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        },
        other => {
            tracing::warn!("unknown campaign action: {other}");
            Ok(())
        }
    };

    match result {
        Ok(()) => back(open, "", ""),
        Err(e) => back(form.id, "failed", &super::explain(&e)),
    }
}

fn save_campaign(state: &AppState, user: &User, form: &CampaignForm) -> anyhow::Result<()> {
    // Mailboxes: only those this person may send from. Someone else's
    // mailbox id in the form must not turn into emails in someone else's name.
    let allowed: Vec<i64> = state
        .store
        .list_accounts(user.id)?
        .iter()
        .map(|account| account.id)
        .filter(|id| form.account.contains(id) && state.store.may_write(user.id, *id).unwrap_or(false))
        .collect();

    let timezone = Some(form.timezone.trim())
        .filter(|name| crate::when::parse_zone(name).is_some())
        .unwrap_or_default()
        .to_string();

    state.store.update_campaign(
        user.id,
        form.id,
        &CampaignEdit {
            name: form.name.clone(),
            target_url: form.target_url.clone(),
            from_accounts: allowed,
            daily_limit: form.daily_limit,
            per_account_limit: form.per_account_limit,
            send_from_hour: form.send_from_hour,
            send_to_hour: form.send_to_hour,
            skip_weekend: form.skip_weekend.is_some(),
            pace_seconds: form.pace_seconds,
            timezone,
            footer: form.footer.clone(),
            unsubscribe: form.unsubscribe.is_some(),
            signature: form.signature.is_some(),
            verify: form.verify.is_some(),
            skip_known: form.skip_known.is_some(),
            bounce_stop: form.bounce_stop,
            ramp: form.ramp,
            ai_opener: form.ai_opener.is_some(),
            ai_sort: form.ai_sort.is_some(),
            track_opens: form.track_opens.is_some(),
            track_clicks: form.track_clicks.is_some(),
            company_rule: form.company_rule.clone(),
            booking_page: form.booking_page,
            local_time: form.local_time.is_some(),
        },
    )
}

/// A ready chain for a goal: three emails with delays, in the campaign's words.
/// What the person cannot avoid writing themselves (what they do, what they offer)
/// stands in the emails as a "[fill in: …]" mark: with it the campaign will not launch.
/// `false` means there is no ready chain for this goal.
fn fill_chain(store: &crate::store::Store, campaign_id: i64, goal: &str, locale: &str) -> anyhow::Result<bool> {
    let dict = crate::i18n::dictionary(locale);
    let word = |key: String| dict.get(&key).cloned().unwrap_or_default();
    if word(format!("chain_{goal}_1_body")).is_empty() {
        return Ok(false);
    }
    for position in 1..=3i64 {
        let body = word(format!("chain_{goal}_{position}_body"));
        if body.is_empty() {
            break;
        }
        // The chain may have fewer than three emails: the missing ones are created.
        while (store.campaign_steps(campaign_id)?.len() as i64) < position {
            anyhow::ensure!(store.add_step(campaign_id)?.is_some(), crate::i18n::told("told_campaign_full"));
        }
        store.save_step(
            campaign_id,
            &Step {
                position,
                delay_days: word(format!("chain_{goal}_{position}_days")).trim().parse().unwrap_or(if position == 1 { 0 } else { 4 }),
                subject: word(format!("chain_{goal}_{position}_subject")),
                body,
                same_thread: true,
                ..Step::default()
            },
        )?;
    }
    Ok(true)
}

/// The stages accepted for a goal, in the campaign's language. Links and plain
/// correspondence have no stages of their own: the path there is the old one.
fn default_stages(goal: &str, locale: &str) -> Vec<String> {
    crate::i18n::dictionary(locale)
        .get(&format!("goal_stages_{goal}"))
        .map(|line| line.split('|').map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).collect())
        .unwrap_or_default()
}

/// An amount in digits: "120,000 ₽". Without the campaign's currency, just a number.
fn money(value: i64, currency: &str, locale: &str) -> String {
    let number = crate::analytics::grouped(value, locale);
    if currency.trim().is_empty() { number } else { format!("{number}\u{a0}{}", currency.trim()) }
}

/// What is wrong with the domains the campaign writes from, by what is
/// already known about them (see the "Deliverability" screen). `None` means no issues or
/// the domains have not been checked yet.
fn domain_warning(state: &AppState, user_id: i64, id: i64) -> Option<String> {
    let campaign = state.store.get_campaign(user_id, id).ok()??;
    let accounts = state.store.list_accounts(user_id).ok()?;

    let mut troubled: Vec<String> = Vec::new();
    for account in accounts.iter().filter(|account| campaign.from_accounts.contains(&account.id)) {
        let domain = crate::delivery::domain_of(&account.email);
        let Some(health) = crate::delivery::known(&state.store, &domain) else { continue };
        // We talk about what gets emails cut: a blacklist and
        // missing records. A weak DMARC policy is no obstacle to launch.
        let serious = health.gaps().iter().any(|gap| matches!(*gap, "listed" | "mx" | "spf" | "dmarc"));
        if serious && !troubled.contains(&domain) {
            troubled.push(domain);
        }
    }
    (!troubled.is_empty()).then(|| format!("{} {}", crate::i18n::word("outreach_started_but"), troubled.join(", ")))
}

/// Whether the campaign is ready to launch.
///
/// Three conditions, and each was verified by real pain: without mailboxes there is nothing
/// to write from, without a first email nothing to send, without recipients nobody to send to.
fn ready_to_start(state: &AppState, user_id: i64, id: i64) -> anyhow::Result<()> {
    let Some(campaign) = state.store.get_campaign(user_id, id)? else {
        anyhow::bail!(crate::i18n::told("told_no_campaign"));
    };

    anyhow::ensure!(!campaign.from_accounts.is_empty(), crate::i18n::told("told_campaign_no_box"));

    let steps = state.store.campaign_steps(id)?;
    let first = steps.iter().find(|s| s.position == 1);
    anyhow::ensure!(
        first.map(|s| !s.subject.trim().is_empty() && !s.body.trim().is_empty())
            .unwrap_or(false),
        crate::i18n::told("told_campaign_no_text")
    );

    // The email invites picking a time, but there is nowhere to pick: the campaign's booking
    // page is not named or is closed. Each such email would land in
    // "not enough data": better to say it once and before launch.
    let asks = crate::outreach::chain(steps).iter().any(crate::outreach::uses_meeting);
    anyhow::ensure!(!asks || !campaign.booking_slug.is_empty(), crate::i18n::told("told_campaign_no_booking"));

    Ok(())
}

// ── Chain ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct StepForm {
    pub campaign_id: i64,
    #[serde(default)]
    pub action: String,
    /// Which email version to show or send to oneself: `b` is the second.
    #[serde(default)]
    pub variant: String,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub position: i64,
    #[serde(default, deserialize_with = "super::or_zero")]
    pub delay_days: i64,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub subject_b: String,
    #[serde(default)]
    pub body_b: String,
    #[serde(default)]
    pub same_thread: Option<String>,
    /// Whom the email goes to; see `SEND_IF`.
    #[serde(default)]
    pub send_if: String,
    /// What kind of step this is; see `STEP_KINDS`: an email or a manual task.
    #[serde(default)]
    pub kind: String,
}

pub async fn save_step(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<StepForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // Someone else's campaign cannot be touched: the selection is limited by owner.
    if state
        .store
        .get_campaign(user.id, form.campaign_id)
        .ok()
        .flatten()
        .is_none()
    {
        return Redirect::to("/outreach").into_response();
    }

    let result = match form.action.as_str() {
        "add" => state.store.add_step(form.campaign_id).and_then(|added| {
            anyhow::ensure!(added.is_some(), crate::i18n::told("told_campaign_full"));
            Ok(())
        }),
        "drop" => state.store.drop_last_step(form.campaign_id).map(|_| ()),
        // A ready chain for the campaign's goal: the emails are replaced by it whole:
        // the person is asked about this before the form is sent.
        "fill" => state.store.campaign(form.campaign_id).and_then(|campaign| {
            let campaign = campaign.ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_campaign")))?;
            let goal = if campaign.goal.is_empty() { "plain" } else { campaign.goal.as_str() };
            anyhow::ensure!(fill_chain(&state.store, campaign.id, goal, &campaign.lang)?, crate::i18n::told("told_no_ready_chain"));
            Ok(())
        }),
        _ => state.store.save_step(form.campaign_id, &step_of(&form)),
    };

    match result {
        Ok(()) => back(form.campaign_id, "", ""),
        Err(e) => back(form.campaign_id, "failed", &super::explain(&e)),
    }
}

/// A chain email as typed in the form.
fn step_of(form: &StepForm) -> Step {
    Step {
        position: form.position,
        delay_days: form.delay_days,
        subject: form.subject.clone(),
        body: form.body.clone(),
        // The first email starts the thread: it has nothing to continue.
        same_thread: form.position == 1 || form.same_thread.is_some(),
        subject_b: form.subject_b.clone(),
        body_b: form.body_b.clone(),
        send_if: form.send_if.clone(),
        kind: form.kind.clone(),
    }
}

// ── Recipients ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ProspectForm {
    pub action: String,
    #[serde(default)]
    pub campaign_id: i64,
    #[serde(default)]
    pub id: i64,
    /// A recipient list: a table with a header, or lines however they come.
    #[serde(default)]
    pub list: String,
    /// Where the list comes from; see `SOURCES`.
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub placement_url: String,
    #[serde(default)]
    pub price: String,
    #[serde(default)]
    pub note: String,
    /// What to move the recipient to: `resume`, `agreed`, `lost`, `stop`,
    /// `delete`.
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub opener: String,
    #[serde(default)]
    pub fields: String,
    /// Which funnel stage to put them on (from one).
    #[serde(default, deserialize_with = "super::or_zero")]
    pub stage: i64,
    /// The deal amount as the person wrote it: "120 000"; "5k" we will not understand.
    #[serde(default)]
    pub value: String,
    /// Why it was lost; see `LOST_WHY`.
    #[serde(default)]
    pub why: String,
    /// For how many days to postpone: "not now".
    #[serde(default, deserialize_with = "super::or_zero")]
    pub days: i64,
}

pub async fn prospect_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<ProspectForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    // The campaign is one's own or one the person was let into to manage recipients.
    let Ok(Some(seen)) = state.store.campaign_for(user.id, form.campaign_id) else {
        return Redirect::to("/outreach").into_response();
    };
    let (campaign, role) = (seen.campaign, seen.role);
    // A viewer changes nothing; only the owner deletes a recipient.
    if !role.may_work() || (role != Rights::Owner && form.action == "state" && form.to == "delete") {
        return back(campaign.id, "failed", &crate::i18n::word("told_campaign_view"));
    }

    if form.action == "import" {
        return match import(&state, &campaign, &form.list, form.source.trim()) {
            Ok(summary) => back(campaign.id, "saved", &summary),
            Err(e) => back(campaign.id, "failed", &super::explain(&e)),
        };
    }

    // Everything else is about one recipient, and they must be from this same
    // campaign: an id in the form permits nothing by itself.
    let prospect = match state.store.prospect(form.id) {
        Ok(Some(prospect)) if prospect.campaign_id == campaign.id => prospect,
        _ => return back(campaign.id, "", ""),
    };
    // What goes into the recipient's log next was done by this person.
    let mark = state.store.events_mark(prospect.id).unwrap_or(i64::MAX);

    let result = match form.action.as_str() {
        "placement" => state.store.set_placement(prospect.id, &form.placement_url, &form.price, &form.note),
        "edit" => edit_prospect(&state, &campaign, &prospect, &form),
        "state" => move_prospect(&state, &campaign, &prospect, &form.to, &form.why),
        "stage" => stage_prospect(&state, &campaign, &prospect, form.stage),
        "later" => later_prospect(&state, &campaign, &prospect, form.days),
        "value" => {
            let value = crate::store::outreach::parse_price(&form.value);
            state.store.set_prospect_value(prospect.id, value).and_then(|()| state.store.log_event(prospect.id, "value", &money(value, &campaign.currency, &campaign.lang)))
        }
        other => {
            tracing::warn!("unknown prospect action: {other}");
            Ok(())
        }
    };
    state.store.sign_events(prospect.id, mark, user.id).ok();

    match result {
        Ok(()) => back(campaign.id, "", ""),
        Err(e) => back(campaign.id, "failed", &super::explain(&e)),
    }
}

/// Goals for writing to people who never contacted you: part of the cold module.
const COLD_GOALS: [&str; 3] = ["links", "press", "hiring"];

/// Where a list of recipients comes from, when the cold module is off: sequences go to
/// people who contacted you or are your customers, and the source is kept with each of them.
const SOURCES: [&str; 5] = ["form", "wrote", "customers", "event", "api"];

/// Adds recipients from the pasted list and says what came of it.
fn import(state: &AppState, campaign: &Campaign, list: &str, source: &str) -> anyhow::Result<String> {
    let (mut leads, skipped) = crate::outreach::read_leads(list);
    anyhow::ensure!(!leads.is_empty() || skipped > 0, crate::i18n::told("told_import_empty"));

    let (mut added, mut updated, mut same, mut stopped, mut bad) = (0, 0, 0, 0, skipped);
    if !crate::license::cold(&state.store) {
        anyhow::ensure!(SOURCES.contains(&source), crate::i18n::told("told_import_source"));
        // Finding an address on a site is part of the cold module: a line without one is skipped.
        let before = leads.len();
        leads.retain(|lead| !lead.email.trim().is_empty());
        bad += before - leads.len();
        for lead in &mut leads {
            lead.vars.insert("source".into(), serde_json::Value::String(crate::i18n::word(&format!("outreach_source_{source}"))));
        }
    }
    for lead in &leads {
        match state.store.add_prospect(campaign, lead) {
            Ok(Added::New(_)) => added += 1,
            Ok(Added::Updated(_)) => updated += 1,
            Ok(Added::Same(_)) => same += 1,
            Ok(Added::Stopped) => stopped += 1,
            Err(_) => bad += 1,
        }
    }
    tracing::info!("outreach: prospects added: {added}, updated: {updated}");

    // The result in words: the person pasted five hundred lines and must know how many
    // of them became recipients and where the rest went.
    let parts: Vec<String> = [
        ("outreach_import_added", added),
        ("outreach_import_updated", updated),
        ("outreach_import_same", same),
        ("outreach_import_stopped", stopped),
        ("outreach_import_bad", bad),
    ]
    .iter()
    .filter(|(key, count)| *count > 0 || *key == "outreach_import_added")
    .map(|(key, count)| format!("{} {count}", crate::i18n::word(key)))
    .collect();
    Ok(parts.join(" · "))
}

fn edit_prospect(state: &AppState, campaign: &Campaign, prospect: &Prospect, form: &ProspectForm) -> anyhow::Result<()> {
    let email = form.email.trim().to_lowercase();
    // Changing the address in the middle of a conversation means sending reminders to another
    // person: the address is edited only while the first email has not left.
    let email = if prospect.step_done > 0 { prospect.email.clone() } else { email };

    if !email.is_empty() && email != prospect.email {
        anyhow::ensure!(email.contains('@'), crate::i18n::told("told_bad_address"));
        anyhow::ensure!(
            state.store.suppressed(campaign.user_id, &email)?.is_none(),
            crate::i18n::told("told_address_stopped")
        );
    }

    let fields = serde_json::Value::Object(crate::outreach::read_fields(&form.fields)).to_string();
    state.store.edit_prospect(prospect.id, &email, &form.name, &form.opener, &fields)
}

/// Puts a recipient on a funnel stage. The last stage is a win: the same as
/// "agreed" with the button.
fn stage_prospect(state: &AppState, campaign: &Campaign, prospect: &Prospect, stage: i64) -> anyhow::Result<()> {
    let store = &state.store;
    // People enter the funnel after a reply: for someone silent there is nothing to assign a stage from.
    anyhow::ensure!(matches!(prospect.status.as_str(), "replied" | "agreed" | "placed" | "lost" | "later"), crate::i18n::told("told_stage_early"));
    let Some(name) = campaign.stage_name(stage).map(str::to_string) else {
        anyhow::bail!(crate::i18n::told("told_stage_none"));
    };
    if stage as usize == campaign.stages.len() {
        move_prospect(state, campaign, prospect, "agreed", "")?;
    } else {
        store.set_prospect_stage(prospect.id, stage)?;
    }
    store.log_event(prospect.id, "stage", &name)
}

/// A check finding in words: which email it is about and what is wrong.
fn finding_text(finding: &crate::precheck::Finding, dict: &std::collections::HashMap<String, String>) -> String {
    let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let place = if finding.step == 0 { word("report_step_back") } else { format!("{} {}", word("report_step"), finding.step) };
    let mut text = word(&format!("precheck_{}", finding.key));
    // "name · 1 / 3": the variable, and how many recipients lack it.
    if let Some((name, (count, total))) = finding.detail.split_once(" · ").and_then(|(name, counts)| Some((name, counts.split_once(" / ")?))) {
        text = text.replace("{name}", name).replace("{count}", count).replace("{total}", total);
    }
    format!("{place}: {}", text.replace("{n}", &finding.detail).replace("{what}", &finding.detail))
}

/// What the pre-launch check says about the campaign: (is it trouble, the words).
fn findings(store: &crate::store::Store, campaign: &Campaign, dict: &std::collections::HashMap<String, String>) -> anyhow::Result<Vec<(bool, String)>> {
    let steps = crate::outreach::chain(store.campaign_steps(campaign.id)?);
    let back = store.comeback_step(campaign.id)?.filter(|step| !step.body.trim().is_empty());
    let people = store.prospects_active(campaign.id, crate::outreach::MAX_LEADS as i64)?;
    Ok(crate::precheck::check(campaign, &steps, back.as_ref(), &people)
        .iter()
        .map(|finding| (finding.level == crate::precheck::Level::Bad, finding_text(finding, dict)))
        .collect())
}

/// Whether it can be recorded that the recipient replied not by email: they were already written to, and
/// the conversation is not with the person yet.
fn may_reply(prospect: &Prospect) -> bool {
    prospect.step_done > 0 && matches!(prospect.status.as_str(), "writing" | "hold" | "later")
}

/// Whether a recipient can be postponed: "not now". Postponed is someone who was already
/// written to and whose conversation did not end in a win. A bounce, an unsubscribe and
/// the stop list are not cured by time: such people are not written to even a year later.
fn may_later(prospect: &Prospect) -> bool {
    prospect.step_done > 0
        && !prospect.email.is_empty()
        && match prospect.status.as_str() {
            "replied" | "writing" | "hold" | "later" => true,
            "lost" => prospect.why == "silent" || LOST_WHY.contains(&prospect.why.as_str()),
            _ => false,
        }
}

/// Postpones a recipient by `days` days. What happens when the time comes is decided by
/// the campaign: if there is a comeback email, it goes; if not, the recipient lands in
/// "needs a decision".
fn later_prospect(state: &AppState, campaign: &Campaign, prospect: &Prospect, days: i64) -> anyhow::Result<()> {
    let store = &state.store;
    anyhow::ensure!(may_later(prospect), crate::i18n::told("told_later_early"));
    anyhow::ensure!(store.suppressed(campaign.user_id, &prospect.email)?.is_none(), crate::i18n::told("told_address_stopped"));
    // No period named: we take the campaign's, and if there is none, a month.
    let own = store.comeback_step(campaign.id)?.map(|step| step.delay_days).filter(|days| *days > 0);
    let days = if days > 0 { days.min(MAX_LATER_DAYS) } else { own.unwrap_or(LATER_DAYS) };
    let at = chrono::Utc::now().timestamp() + days * 86400;
    store.set_prospect_later(prospect.id, at)?;
    store.log_event(prospect.id, "later", &at.to_string())
}

/// Moves a recipient to another state by the person's word.
fn move_prospect(state: &AppState, campaign: &Campaign, prospect: &Prospect, to: &str, why: &str) -> anyhow::Result<()> {
    let store = &state.store;
    match to {
        // Back to work: the next email leaves no earlier than
        // the chain says, counting from the previous one.
        "resume" => {
            let steps = crate::outreach::chain(store.campaign_steps(campaign.id)?);
            let last = store.sends_of(prospect.id)?.last().map(|send| send.queued_at);
            let next = steps
                .iter()
                .find(|s| s.position == prospect.step_done + 1)
                .zip(last)
                .map(|(step, last)| last + step.delay_days.max(1) * 86400);
            store.resume_prospect(prospect.id, next)?;
        }
        "agreed" => store.set_prospect_state(prospect.id, "agreed", "")?,
        // The step the person was doing is done, or skipped: the chain moves
        // on. The engine itself writes it to the log, with the step's kind.
        "done" | "skip" => {
            anyhow::ensure!(crate::outreach::step_done(store, prospect.id, to == "skip")?, crate::i18n::told("told_no_step"));
            return Ok(());
        }
        // They replied not by email (by phone, in a messenger, at a meeting):
        // the conversation is now with the person, and the chain stops the same way
        // as from an email.
        "replied" => {
            anyhow::ensure!(may_reply(prospect), crate::i18n::told("told_reply_early"));
            store.mark_replied(prospect.id, None, chrono::Utc::now().timestamp())?;
            for colleague in store.hold_colleagues(prospect.id)? {
                store.log_event(colleague, "colleague", &prospect.email)?;
            }
        }
        // Lost, with the reason the person named; if none was named, "refusal".
        "lost" => {
            let why = LOST_WHY.iter().copied().find(|known| *known == why).unwrap_or("declined");
            store.set_prospect_state(prospect.id, "lost", why)?;
            return store.log_event(prospect.id, "lost", why);
        }
        // Never write again: neither from this campaign nor from the next ones.
        "stop" => {
            anyhow::ensure!(!prospect.email.is_empty(), crate::i18n::told("told_bad_address"));
            store.suppress(campaign.user_id, &prospect.email, "manual", &campaign.name)?;
            store.stop_prospects(campaign.user_id, &prospect.email, "suppressed")?;
            store.set_prospect_state(prospect.id, "lost", "suppressed")?;
        }
        "delete" => return store.delete_prospect(prospect.id),
        _ => return Ok(()),
    }
    store.log_event(prospect.id, "manual", to)
}

/// Exporting recipients as a table: what was pasted, plus how it ended.
pub async fn export(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Query(query): axum::extract::Query<OutreachQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(campaign)) = state.store.campaign_for(user.id, query.id.unwrap_or(0)).map(|seen| seen.map(|seen| seen.campaign)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(prospects) = state.store.list_prospects(campaign.id, "", "", 100_000) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    // Custom fields as columns: those that occurred with at least one recipient.
    let mut own: Vec<String> = Vec::new();
    for prospect in &prospects {
        for key in prospect.fields().keys() {
            if !own.contains(key) {
                own.push(key.clone());
            }
        }
    }

    let cell = |text: &str| {
        // Excel would execute a value starting with a formula sign as
        // a formula. Foreign data must not execute: we put an apostrophe.
        let text = if text.starts_with(['=', '+', '-', '@']) { format!("'{text}") } else { text.to_string() };
        if text.contains([',', '"', '\n', '\r']) { format!("\"{}\"", text.replace('"', "\"\"")) } else { text }
    };

    let mut head: Vec<String> = ["domain", "email", "name", "status", "why", "step", "reply", "reply_brief", "placement_url", "price", "note", "stage", "value"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    head.extend(own.iter().map(|key| cell(key)));

    let mut out = String::from("\u{feff}");
    out.push_str(&head.join(","));
    out.push_str("\r\n");
    for prospect in &prospects {
        let fields = prospect.fields();
        let mut row: Vec<String> = vec![
            cell(&prospect.domain),
            cell(&prospect.email),
            cell(&prospect.name),
            cell(&prospect.status),
            cell(&prospect.why),
            prospect.step_done.to_string(),
            cell(&prospect.reply_kind),
            cell(&prospect.reply_brief),
            cell(&prospect.placement_url),
            cell(&prospect.price),
            cell(&prospect.note),
            cell(campaign.stage_name(prospect.stage).unwrap_or_default()),
            prospect.value.to_string(),
        ];
        for key in &own {
            row.push(cell(fields.get(key).and_then(|value| value.as_str()).unwrap_or_default()));
        }
        out.push_str(&row.join(","));
        out.push_str("\r\n");
    }

    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"campaign-{}.csv\"", campaign.id)),
        ],
        out,
    )
        .into_response()
}

// ── Preview and test email ──────────────────────────────────────────────

/// A preview of an email on a live recipient.
///
/// It shows exactly what will leave: with substituted variables, the already
/// chosen phrase variant, the signature and the footer. Without this step a person
/// learns what their email looks like only from a reply "who is {{name}}".
#[derive(Debug, Deserialize)]
pub struct PreviewQuery {
    pub campaign_id: i64,
    pub position: i64,
    #[serde(default)]
    pub prospect_id: i64,
    /// Which email version to view: `b` is the second.
    #[serde(default)]
    pub variant: String,
}

/// A recipient for display: the named one, the first from the list, or a made-up one.
fn sample(state: &AppState, campaign: &Campaign, wanted: i64, variant: &str) -> (Prospect, bool) {
    let listed = state.store.list_prospects(campaign.id, "", "", 50).unwrap_or_default();
    // Versions are split by the parity of the id: to show the second we take
    // a recipient who will get it.
    let want = if variant == "b" { Some(1) } else if variant == "a" { Some(0) } else { None };
    let found = listed
        .iter()
        .find(|p| p.id == wanted)
        .or_else(|| listed.iter().find(|p| want.is_none_or(|v| p.variant() == v)))
        .or_else(|| listed.first())
        .cloned();

    match found {
        Some(mut prospect) => {
            if let Some(v) = want.filter(|v| prospect.variant() != *v) {
                // The id is only for display: it does not go into the database.
                prospect.id += if v == 1 { 1 } else { -1 };
            }
            (prospect, true)
        }
        None => (
            Prospect {
                id: if want == Some(1) { 1 } else { 2 },
                campaign_id: campaign.id,
                domain: "example.com".into(),
                email: "name@example.com".into(),
                name: String::new(),
                vars: "{}".into(),
                status: "ready".into(),
                step_done: 0,
                next_at: None,
                placement_url: String::new(),
                link_ok: false,
                link_rel: String::new(),
                link_anchor: String::new(),
                link_checked_at: None,
                price: String::new(),
                note: String::new(),
                why: String::new(),
                checked_at: None,
                opener: String::new(),
                opener_at: None,
                reply_kind: String::new(),
                reply_brief: String::new(),
                reply_id: None,
                reply_at: None,
                stage: 0,
                stage_at: None,
                value: 0,
                closed_at: None,
                company: String::new(),
            },
            false,
        ),
    }
}

/// The signature of the mailbox the campaign will write from: the first of its mailboxes.
fn first_box(state: &AppState, user: &User, campaign: &Campaign) -> Option<crate::store::users::Account> {
    state
        .store
        .list_accounts(user.id)
        .ok()?
        .into_iter()
        .find(|account| campaign.from_accounts.contains(&account.id))
}

pub async fn preview(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::extract::Query(query): axum::extract::Query<PreviewQuery>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    show_letter(&state, &user, query.campaign_id, query.position, query.prospect_id, &query.variant, None)
}

/// A preview of what is typed in the form right now, even before
/// saving: one wants to see the email before deciding whether to keep
/// the edit.
pub async fn preview_typed(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<StepForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    show_letter(&state, &user, form.campaign_id, form.position, 0, &form.variant, Some(step_of(&form)))
}

fn show_letter(
    state: &AppState,
    user: &User,
    campaign_id: i64,
    position: i64,
    prospect_id: i64,
    variant: &str,
    typed: Option<Step>,
) -> Response {
    let Ok(Some(campaign)) = state.store.get_campaign(user.id, campaign_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(steps) = state.store.campaign_steps(campaign.id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The comeback email (id zero) does not stand in the chain: it is taken separately.
    let stored = if position == 0 {
        state.store.comeback_step(campaign.id).ok().flatten()
    } else {
        steps.iter().find(|s| s.position == position).cloned()
    };
    // What is typed in the form outranks what is saved. An email the chain does not
    // have we will not show even if typed; the comeback email before the first save
    // lives only in the form: we show it.
    let step = match (typed, stored) {
        (Some(typed), Some(_)) => typed,
        (Some(typed), None) if position == 0 => typed,
        (None, Some(stored)) => stored,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let step = &step;

    let (prospect, real) = sample(state, &campaign, prospect_id, variant);
    let signature = first_box(state, user, &campaign).map(|account| account.signature).unwrap_or_default();
    let link = crate::outreach::unsubscribe_url("…");
    let letter = crate::outreach::compose(&campaign, &steps, step, &prospect, &signature, &link, &crate::outreach::meeting_url(&campaign, "…"), None);

    // A made-up recipient lacks everything: that is not the email's trouble, and
    // there is no point scaring anyone with it: we say there are no recipients yet.
    let missing = if real { letter.missing.join(", ") } else { String::new() };

    axum::Json(serde_json::json!({
        "subject": letter.subject,
        "body": letter.body,
        "domain": if real { prospect.domain.as_str() } else { "" },
        "email": if real { prospect.email.as_str() } else { "" },
        "missing": missing,
        "note": if real { String::new() } else { crate::i18n::word("outreach_preview_no_prospects") },
    }))
    .into_response()
}

/// The assistant looks at a chain email through the recipient's eyes: what is typed in
/// the form now. The answer goes into the same box as the preview: with the same
/// fields, and the page's script needs nothing new.
pub async fn review(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Form(form): axum::Form<StepForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(Some(campaign)) = state.store.get_campaign(user.id, form.campaign_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let locale = resolve_locale(&jar, &headers, &LangQuery::default());
    let dict = crate::i18n::dictionary(locale);
    let word = |key: &str| dict.get(key).cloned().unwrap_or_default();
    let said = |title: String, text: String| {
        axum::Json(serde_json::json!({ "subject": title, "body": text, "domain": "", "email": "", "missing": "", "note": "" })).into_response()
    };

    let step = step_of(&form);
    let (subject, body) = if form.variant == "b" && step.has_b() { step.text(1) } else { step.text(0) };
    let access = match crate::assist::access_of(&state.store, &state.key, user.id) {
        Ok(Some(access)) => access,
        _ => return said(word("review_title"), word("review_no_assistant")),
    };
    // The findings are in the campaign's language: the email is written in it.
    let language = if campaign.lang == "ru" { "Russian" } else { "English" };
    match crate::assist::review(&access, subject, body, language).await {
        Ok(remarks) if remarks.is_empty() => said(word("review_title"), word("review_fine")),
        Ok(remarks) => {
            let lines: Vec<String> = remarks
                .iter()
                .enumerate()
                .map(|(index, remark)| if remark.fix.is_empty() { format!("{}. {}", index + 1, remark.what) } else { format!("{}. {}\n   → {}", index + 1, remark.what, remark.fix) })
                .collect();
            said(word("review_title"), lines.join("\n\n"))
        }
        Err(e) => said(word("review_title"), super::explain(&e)),
    }
}

/// A test email to oneself: the same email that goes to the recipient arrives in one's own
/// mailbox, to see how it looks in mail, not in a preview box.
///
/// The button stands in the email form, and what is typed is saved first: sending
/// oneself the old text while the new one is already on screen would be deceiving.
pub async fn test(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<StepForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };
    let Ok(Some(campaign)) = state.store.get_campaign(user.id, form.campaign_id) else {
        return Redirect::to("/outreach").into_response();
    };

    let sent = state
        .store
        .save_step(campaign.id, &step_of(&form))
        .and_then(|_| send_test(&state, &user, &campaign, &form));
    match sent {
        Ok(address) => back(campaign.id, "saved", &format!("{} {address}", crate::i18n::word("outreach_test_sent"))),
        Err(e) => back(campaign.id, "failed", &super::explain(&e)),
    }
}

fn send_test(state: &AppState, user: &User, campaign: &Campaign, form: &StepForm) -> anyhow::Result<String> {
    let account = first_box(state, user, campaign)
        .filter(|account| state.store.may_write(user.id, account.id).unwrap_or(false))
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_campaign_no_box")))?;

    let steps = state.store.campaign_steps(campaign.id)?;
    let back = if form.position == 0 { state.store.comeback_step(campaign.id)? } else { None };
    let step = back
        .as_ref()
        .or_else(|| steps.iter().find(|s| s.position == form.position))
        .ok_or_else(|| anyhow::Error::new(crate::i18n::told("told_no_campaign")))?;

    let (prospect, _) = sample(state, campaign, 0, &form.variant);
    // The unsubscribe link in a test email leads to the same page the recipient
    // will see, only there is nobody to unsubscribe on it.
    let link = crate::outreach::unsubscribe_url("test");
    let letter = crate::outreach::compose(campaign, &steps, step, &prospect, &account.signature, &link, &crate::outreach::meeting_url(campaign, "test"), None);

    anyhow::ensure!(
        !letter.subject.trim().is_empty() && !letter.body.trim().is_empty(),
        crate::i18n::told("told_campaign_no_text")
    );
    // A test email leaves even with gaps: that is exactly what it is for, to
    // see them. Such an email will not go to a recipient; see `outreach::send_step`.

    let outgoing = crate::smtp::Outgoing {
        from_name: account.label.clone(),
        from_addr: account.email.clone(),
        to: vec![account.email.clone()],
        subject: letter.subject.clone(),
        text: letter.body,
        ..Default::default()
    };
    let prepared = crate::smtp::build(&outgoing)?;
    let queued = state.store.enqueue_mail(&crate::store::outbox::NewQueued {
        user_id: user.id,
        account_id: account.id,
        subject: letter.subject,
        recipients: prepared.recipients.clone(),
        raw: prepared.raw.clone(),
        message_id: prepared.message_id.clone(),
        send_at: chrono::Utc::now().timestamp(),
    })?;
    // The email was not written by the editor: undo simply takes it off sending.
    state.store.set_mail_kind(queued, "auto")?;

    Ok(account.email)
}

// ── Stop list ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct StopForm {
    pub action: String,
    #[serde(default)]
    pub campaign_id: i64,
    #[serde(default)]
    pub id: i64,
    /// Addresses and domains: one per line, separated by commas or spaces.
    #[serde(default)]
    pub list: String,
    /// The frequency cap in days, for the `gap` action.
    #[serde(default, deserialize_with = "super::or_zero")]
    pub days: i64,
}

pub async fn stop_action(
    State(state): State<AppState>,
    jar: CookieJar,
    axum::Form(form): axum::Form<StopForm>,
) -> Response {
    let Some(user) = current_user(&state, &jar) else {
        return Redirect::to("/login").into_response();
    };

    match form.action.as_str() {
        "add" => {
            let (mut added, mut bad) = (0, 0);
            for target in form.list.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';')) {
                if target.trim().is_empty() {
                    continue;
                }
                match state.store.suppress(user.id, target, "manual", "") {
                    Ok(true) => {
                        added += 1;
                        // A stop list entry also stops what is in progress.
                        if let Ok(stopped) = state.store.stop_prospects(user.id, target, "suppressed") {
                            for id in stopped {
                                state.store.log_event(id, "suppressed", target.trim()).ok();
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(_) => bad += 1,
                }
            }
            let mut text = format!("{} {added}", crate::i18n::word("outreach_stop_added"));
            if bad > 0 {
                text.push_str(&format!(" · {} {bad}", crate::i18n::word("outreach_import_bad")));
            }
            back(form.campaign_id, "saved", &text)
        }
        "drop" => {
            if let Err(e) = state.store.unsuppress(user.id, form.id) {
                tracing::warn!("suppression entry not removed: {e:#}");
            }
            back(form.campaign_id, "", "")
        }
        // The frequency cap: one person gets no more than one email in that many days.
        "gap" => match state.store.set_contact_gap(user.id, form.days) {
            Ok(()) => back(form.campaign_id, "saved", &crate::i18n::word(if form.days > 0 { "outreach_cap_on" } else { "outreach_cap_off" })),
            Err(e) => back(form.campaign_id, "failed", &super::explain(&e)),
        },
        other => {
            tracing::warn!("unknown suppression action: {other}");
            back(form.campaign_id, "", "")
        }
    }
}

// ── Unsubscribing: the page the recipient sees ─────────────────────────

/// What to show to whoever came by an unsubscribe link.
enum Leave {
    /// Ask: opening the link is not yet an unsubscribe.
    Ask(String),
    Done(String),
    /// A link from a test email.
    Sample,
    Unknown,
}

fn leave_page(state: &AppState, jar: &CookieJar, headers: &HeaderMap, token: &str, what: Leave) -> Response {
    let locale = resolve_locale(jar, headers, &LangQuery::default());
    let ctx = page_context(locale, jar);
    let (stage, address) = match &what {
        Leave::Ask(address) => ("ask", address.as_str()),
        Leave::Done(address) => ("done", address.as_str()),
        Leave::Sample => ("sample", ""),
        Leave::Unknown => ("unknown", ""),
    };

    let rendered = state.templates.get_template("optout.html").and_then(|template| {
        template.render(minijinja::context! {
            t => ctx.dict.clone(),
            locale => ctx.locale,
            asset_version => asset_version(),
            look => ctx.look,
            stage => stage,
            address => address,
            token => token,
        })
    });

    match rendered {
        Ok(html) => {
            let status = if matches!(what, Leave::Unknown) { StatusCode::NOT_FOUND } else { StatusCode::OK };
            (status, Html(html)).into_response()
        }
        Err(e) => render_error(e.into()),
    }
}

/// An email token is sixteen bytes in hex. Nothing
/// else in the address reaches the database.
fn token_ok(token: &str) -> bool {
    token.len() == 32 && token.chars().all(|c| c.is_ascii_hexdigit())
}

/// The unsubscribe page. Opening it is not yet unsubscribing: links from emails
/// are also opened by mail filters checking whether they lead to trouble, and
/// unsubscribing "on visit" would unsubscribe people without their knowledge.
pub async fn leave_ask(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Path(token): axum::extract::Path<String>,
) -> Response {
    if token == "test" {
        return leave_page(&state, &jar, &headers, &token, Leave::Sample);
    }
    if !token_ok(&token) {
        return leave_page(&state, &jar, &headers, "", Leave::Unknown);
    }
    match state.store.send_by_token(&token) {
        Ok(Some(send)) => {
            let done = state.store.suppressed(send.user_id, &send.to_addr).ok().flatten().is_some();
            let what = if done { Leave::Done(send.to_addr) } else { Leave::Ask(send.to_addr) };
            leave_page(&state, &jar, &headers, &token, what)
        }
        // Not a campaign email: possibly a mailing email: it has its own
        // page, in the list's language.
        _ => super::mailing::leave(&state, &jar, &token, None)
            .unwrap_or_else(|| leave_page(&state, &jar, &headers, "", Leave::Unknown)),
    }
}

/// The unsubscribe itself: a button on the page or the recipient's mail program:
/// it sends a request here by itself when the person presses its "unsubscribe"
/// (RFC 8058).
pub async fn leave(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::extract::Path(token): axum::extract::Path<String>,
    body: String,
) -> Response {
    if token == "test" {
        return leave_page(&state, &jar, &headers, &token, Leave::Sample);
    }
    if !token_ok(&token) {
        return leave_page(&state, &jar, &headers, "", Leave::Unknown);
    }
    let Ok(Some(send)) = state.store.send_by_token(&token) else {
        // A mailing email: unsubscribing from the list, or, with the same page,
        // the return of someone who changed their mind.
        let act = if body.split('&').any(|pair| pair == "back=1") { "back" } else { "leave" };
        return super::mailing::leave(&state, &jar, &token, Some(act))
            .unwrap_or_else(|| leave_page(&state, &jar, &headers, "", Leave::Unknown));
    };

    let store = &state.store;
    let done = match (store.campaign(send.campaign_id), store.prospect(send.prospect_id)) {
        (Ok(Some(campaign)), Ok(Some(prospect))) => {
            crate::outreach::opt_out(store, &campaign, &prospect, "unsubscribed", "")
        }
        // The campaign no longer exists, but the email does, and the link in it must
        // work: the address goes to its owner's stop list.
        _ => store.suppress(send.user_id, &send.to_addr, "unsubscribed", "").and_then(|_| {
            for id in store.stop_prospects(send.user_id, &send.to_addr, "unsubscribed")? {
                store.log_event(id, "unsubscribed", "")?;
            }
            Ok(())
        }),
    };

    if let Err(e) = done {
        tracing::error!("unsubscribe not recorded: {e:#}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    leave_page(&state, &jar, &headers, &token, Leave::Done(send.to_addr))
}
