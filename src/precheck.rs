// SPDX-License-Identifier: LicenseRef-mailrust-EE
//! Checking a campaign before launch.
//!
//! Launch is the only irreversible action in outreach: after it emails
//! go to live people, and they cannot be brought back. An email with "[fill in: what you
//! do]" in place of the point, with a variable name that no
//! recipient has, or with a subject in CAPS is noticed only by the replies.
//!
//! The check looks at the chain with the same eyes as the engine: a variable's
//! value is looked up by the same function as at substitution, and "not enough
//! data" here means exactly what "the email did not leave" would mean later.
//!
//! Findings are of two kinds. Trouble (`Bad`) stops the launch: with it emails
//! either do not leave at all, or leave in a form better not sent.
//! Advice (`Warn`) only speaks: the person decides.

use std::collections::BTreeMap;

use crate::outreach::{Fill, hard_names, has_value, render_with, uses_meeting};
use crate::store::outreach::{Campaign, Prospect, Step};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Bad,
    Warn,
}

/// One finding. `key` says what is wrong (its word is in the dictionary:
/// `precheck_<key>`), `step` says which email it is about (zero is
/// the comeback email), `detail` is the data: the variable name, the words found,
/// numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    pub key: &'static str,
    pub step: i64,
    pub detail: String,
}

/// The longest email that is still read whole, and the longest
/// subject that fits in an email list row.
const BODY_MAX: usize = 1200;
const BODY_MIN: usize = 60;
const SUBJECT_MAX: usize = 70;

/// Words that trip up spam filters and people alike.
const SPAM_WORDS: [&str; 22] = [
    "бесплатно",
    "гарантия",
    "гарантируем",
    "100%",
    "срочно",
    "только сегодня",
    "без вложений",
    "заработок",
    "выигра",
    "нажмите здесь",
    "кликните",
    "free",
    "guarantee",
    "act now",
    "risk-free",
    "winner",
    "click here",
    "limited time",
    "urgent",
    "$$$",
    "no obligation",
    "cash",
];

/// The places a ready chain leaves for the person's words:
/// "[fill in: what you do]". They must not go out like that. One mark per interface
/// language, in lower case: the ready chains are written in each of them.
const BLANKS: [&str; 10] = [
    "[впишите", "[fill in", "[ergänzen", "[invullen", "[à compléter",
    "[completa", "[da completare", "[uzupełnij", "[preencha", "[doplňte",
];

/// All findings for a campaign chain. `people` are those who may still get
/// emails: it is counted by them who will lack data.
pub fn check(campaign: &Campaign, steps: &[Step], comeback: Option<&Step>, people: &[Prospect]) -> Vec<Finding> {
    let mut out = Vec::new();
    let letters: Vec<&Step> = steps.iter().chain(comeback).filter(|step| !step.manual()).collect();

    for step in &letters {
        let texts = [step.subject.as_str(), step.body.as_str(), step.subject_b.as_str(), step.body_b.as_str()];
        let at = step.position;
        let mut note = |level: Level, key: &'static str, detail: String| out.push(Finding { level, key, step: at, detail });

        // A place for one's own words was left as it was.
        if let Some(blank) = texts.iter().find_map(|text| blank_in(text)) {
            note(Level::Bad, "blank", blank);
        }
        // The variable braces do not match: "{{name}" would go out as is.
        if texts.iter().any(|text| text.matches("{{").count() != text.matches("}}").count()) {
            note(Level::Bad, "braces", String::new());
        }

        let body = step.body.trim();
        let length = body.chars().count();
        if length > BODY_MAX {
            note(Level::Warn, "long", length.to_string());
        } else if length < BODY_MIN && at != 0 {
            note(Level::Warn, "short", length.to_string());
        }
        let subject = step.subject.trim();
        if subject.chars().count() > SUBJECT_MAX {
            note(Level::Warn, "subject_long", subject.chars().count().to_string());
        }
        let letters_in: Vec<char> = subject.chars().filter(|c| c.is_alphabetic()).collect();
        if letters_in.len() >= 8 && letters_in.iter().filter(|c| c.is_uppercase()).count() * 10 >= letters_in.len() * 7 {
            note(Level::Warn, "subject_caps", String::new());
        }
        if subject.contains("!!") || body.contains("!!") || subject.matches('!').count() + body.matches('!').count() > 3 {
            note(Level::Warn, "shout", String::new());
        }
        let lower = format!("{subject}\n{body}").to_lowercase();
        let spam: Vec<&str> = SPAM_WORDS.iter().copied().filter(|word| lower.contains(word)).collect();
        if !spam.is_empty() {
            note(Level::Warn, "spam_words", spam.join(", "));
        }
        let links = body.matches("http://").count() + body.matches("https://").count();
        if links > 2 {
            note(Level::Warn, "links_many", links.to_string());
        }
        if step.has_b() && step.body_b.trim() == body && (step.subject_b.trim().is_empty() || step.subject_b.trim() == subject) {
            note(Level::Warn, "same_ab", String::new());
        }
        // A reminder the next day reads as pressure.
        if at > 1 && step.delay_days < 2 {
            note(Level::Warn, "fast", step.delay_days.to_string());
        }
    }

    // The first email separately: it alone comes to a stranger.
    if let Some(first) = steps.iter().find(|step| step.position == 1) {
        if !first.body.contains("{{") && !first.subject.contains("{{") && !first.body.trim().is_empty() {
            out.push(Finding { level: Level::Warn, key: "no_personal", step: 1, detail: String::new() });
        }
        let says_out = |text: &str| {
            let lower: String = text.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
            lower.contains("{{отписка") || lower.contains("{{unsubscribe")
        };
        if !campaign.unsubscribe && !says_out(&campaign.footer) && !says_out(&first.body) {
            out.push(Finding { level: Level::Warn, key: "no_optout", step: 1, detail: String::new() });
        }
    }
    // The email invites picking a time, while the campaign has no booking page.
    if let Some(step) = letters.iter().find(|step| uses_meeting(step)).filter(|_| campaign.booking_slug.is_empty()) {
        out.push(Finding { level: Level::Bad, key: "no_meeting", step: step.position, detail: String::new() });
    }

    // Who will lack data. A variable's value is looked up by the same function as
    // at substitution, with a booking link that "is as if there": it is
    // mentioned separately above.
    //
    // The check runs every time the campaign screen opens, and a full
    // campaign is five thousand people for eight emails: assembling every email
    // for everyone takes long. An email without phrase variants has one text for all:
    // which variables it needs is learned once, and per recipient whether they have
    // each. An email with variants is counted by the substitution itself: which variant
    // falls to whom only it knows.
    let texts: Vec<String> = letters.iter().map(|step| format!("{}\n{}\n{}\n{}", step.subject, step.body, step.subject_b, step.body_b)).collect();
    let wanted: Vec<Option<Vec<String>>> = texts.iter().map(|text| hard_names(text)).collect();
    let mut all: Vec<&str> = wanted.iter().flatten().flatten().map(String::as_str).collect();
    all.sort_unstable();
    all.dedup();
    let idle = all.is_empty() && wanted.iter().all(Option::is_some);
    let mut lacking: Vec<BTreeMap<String, usize>> = vec![BTreeMap::new(); letters.len()];
    for prospect in people {
        // Not a single variable without a fallback word: nothing can be missing.
        if idle {
            break;
        }
        let fields = prospect.fields();
        let fill = Fill { prospect, campaign, unsubscribe: "", meeting: "-" };
        let absent: Vec<&str> = all.iter().copied().filter(|name| !has_value(name, &fill, &fields)).collect();
        for ((text, names), lacking) in texts.iter().zip(&wanted).zip(lacking.iter_mut()) {
            match names {
                Some(names) => {
                    for name in names.iter().filter(|name| absent.contains(&name.as_str())) {
                        *lacking.entry(name.clone()).or_default() += 1;
                    }
                }
                None => {
                    let mut missing = Vec::new();
                    render_with(text, &fill, &fields, &mut missing);
                    missing.sort();
                    missing.dedup();
                    for name in missing {
                        *lacking.entry(name).or_default() += 1;
                    }
                }
            }
        }
    }
    for (step, lacking) in letters.iter().zip(lacking) {
        for (name, count) in lacking {
            // Nobody has it: this is not a gap in the list but a variable name
            // that does not exist: the email will leave to nobody.
            let (level, key) = if count == people.len() { (Level::Bad, "nobody_has") } else { (Level::Warn, "some_lack") };
            out.push(Finding { level, key, step: step.position, detail: format!("{name} · {count} / {}", people.len()) });
        }
    }

    // Trouble first, within a kind in the order of the emails.
    out.sort_by_key(|finding| (finding.level == Level::Warn, if finding.step == 0 { i64::MAX } else { finding.step }));
    out
}

/// A place for one's own words left in the text, whole, with the brackets.
fn blank_in(text: &str) -> Option<String> {
    // Each bracket of the text itself is compared with the marks, not an offset found in a
    // lowercased copy: lowering changes the byte length of some letters ("ẞ" becomes "ß"),
    // and the cut would then land beside the mark or inside a letter.
    let longest = BLANKS.iter().map(|mark| mark.chars().count()).max().unwrap_or(0);
    text.match_indices('[').find_map(|(at, _)| {
        let tail = &text[at..];
        let head: String = tail.chars().take(longest).flat_map(char::to_lowercase).collect();
        BLANKS.iter().any(|mark| head.starts_with(mark)).then(|| {
            let end = tail.find(']').map(|end| end + 1).unwrap_or(tail.len());
            tail[..end].chars().take(80).collect()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::store::models::Role;
    use crate::store::outreach::{Added, Lead};

    fn stand() -> (Store, Campaign) {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", Role::Admin).unwrap();
        let id = store.create_campaign(user, "Test", "", "plain", "en", "", "Unsubscribe: {{unsubscribe}}").unwrap();
        (store.clone(), store.campaign(id).unwrap().unwrap())
    }

    fn step(position: i64, subject: &str, body: &str) -> Step {
        Step { position, delay_days: if position == 1 { 0 } else { 4 }, subject: subject.into(), body: body.into(), same_thread: true, ..Step::default() }
    }

    fn people(store: &Store, campaign: &Campaign, rows: &[(&str, &str, &str)]) -> Vec<Prospect> {
        rows.iter()
            .map(|(email, name, company)| {
                let mut lead = Lead { email: email.to_string(), name: name.to_string(), ..Default::default() };
                if !company.is_empty() {
                    lead.vars.insert("company".into(), company.to_string().into());
                }
                match store.add_prospect(campaign, &lead).unwrap() {
                    Added::New(id) | Added::Updated(id) | Added::Same(id) => store.prospect(id).unwrap().unwrap(),
                    Added::Stopped => panic!("the address is on the stop list"),
                }
            })
            .collect()
    }

    fn keys(found: &[Finding]) -> Vec<(Level, &'static str, i64)> {
        found.iter().map(|finding| (finding.level, finding.key, finding.step)).collect()
    }

    const GOOD: &str = "Hello, {{name|colleagues}}!\n\nI am writing about {{domain}}: we check cars by VIN in batches and could show you on your own examples. Would a call this week work?";

    #[test]
    fn a_good_chain_has_no_findings() {
        let (store, campaign) = stand();
        let folk = people(&store, &campaign, &[("olga@blog.test", "Olga", ""), ("petr@shop.test", "", "")]);
        let steps = vec![step(1, "A question about {{domain}}", GOOD), step(2, "", "A reminder about the email above: I can send a sample report if that makes it easier to decide.")];
        assert_eq!(check(&campaign, &steps, None, &folk), Vec::new());
    }

    #[test]
    fn trouble_stops_the_launch_and_advice_only_speaks() {
        let (store, campaign) = stand();
        let folk = people(&store, &campaign, &[("olga@blog.test", "Olga", "Acme"), ("petr@shop.test", "", ""), ("ira@news.test", "Ira", "")]);
        let steps = vec![
            step(1, "URGENT!!! LIMITED TIME FREE", "Hello, {{name}}! We help companies like {{company}} [fill in: what you do]. {{position}} will appreciate it."),
            Step { delay_days: 1, ..step(2, "", "Well?") },
            step(3, "", "Pick a time: {{meeting}}, and tell me, {{name|colleague}, whether it suits you."),
        ];
        let found = check(&campaign, &steps, None, &folk);
        let got = keys(&found);
        // Trouble: a place for one's own words, a variable nobody has, unmatched braces, a booking link without a page.
        for bad in [(Level::Bad, "blank", 1), (Level::Bad, "nobody_has", 1), (Level::Bad, "braces", 3), (Level::Bad, "no_meeting", 3)] {
            assert!(got.contains(&bad), "{bad:?} is not among {got:?}");
        }
        // Advice: some will lack a name and a company, the subject shouts, spam words, a reminder the next day, too short.
        for warn in [(Level::Warn, "some_lack", 1), (Level::Warn, "subject_caps", 1), (Level::Warn, "shout", 1), (Level::Warn, "spam_words", 1), (Level::Warn, "fast", 2), (Level::Warn, "short", 2)] {
            assert!(got.contains(&warn), "{warn:?} is not among {got:?}");
        }
        // Trouble stands first.
        let first_warn = got.iter().position(|(level, _, _)| *level == Level::Warn).unwrap();
        assert!(got[..first_warn].iter().all(|(level, _, _)| *level == Level::Bad) && got[first_warn..].iter().all(|(level, _, _)| *level == Level::Warn));
        // The finding says what exactly: the place, the variable and how many lack it.
        let detail = |key: &str| found.iter().filter(|finding| finding.key == key).map(|finding| finding.detail.clone()).collect::<Vec<_>>();
        assert_eq!(detail("blank"), vec!["[fill in: what you do]".to_string()]);
        assert_eq!(detail("nobody_has"), vec!["position · 3 / 3".to_string()]);
        assert_eq!(detail("some_lack"), vec!["company · 2 / 3".to_string(), "name · 1 / 3".to_string()]);
    }

    /// The ready chains leave places for the person's words in every interface language,
    /// and each language words its mark its own way: every one of them must be caught.
    #[test]
    fn blanks_are_found_in_every_language() {
        let all = crate::i18n::baked();
        let en = &all.iter().find(|(code, _)| *code == "en").unwrap().1;
        let with_blanks: Vec<&String> = en.iter().filter(|(_, text)| text.contains("[fill in")).map(|(key, _)| key).collect();
        assert!(!with_blanks.is_empty());
        for (code, dict) in &all {
            for key in &with_blanks {
                let found = blank_in(&dict[*key]);
                // A long place is shown cut to 80 letters, so only its start is certain.
                assert!(found.as_deref().is_some_and(|blank| blank.starts_with('[')), "{code} {key}: {found:?}");
            }
        }
    }

    /// Lowering a letter can change its length in bytes; the place is still cut whole.
    #[test]
    fn a_blank_after_a_letter_that_shrinks_is_cut_whole() {
        assert_eq!(blank_in("GROẞE Grüße, [Ergänzen: Ihr Angebot] danke").as_deref(), Some("[Ergänzen: Ihr Angebot]"));
        assert_eq!(blank_in("[À COMPLÉTER : votre offre]").as_deref(), Some("[À COMPLÉTER : votre offre]"));
        assert_eq!(blank_in("Siehe [1] und [2]"), None);
    }

    #[test]
    fn a_first_email_without_substitutions_and_without_opt_out_is_noticed() {
        let (_, mut campaign) = stand();
        campaign.unsubscribe = false;
        campaign.footer = String::new();
        let steps = vec![step(1, "Cooperation", "Good afternoon. We check cars by VIN and would like to offer you cooperation on favourable terms.")];
        assert_eq!(keys(&check(&campaign, &steps, None, &[])), vec![(Level::Warn, "no_personal", 1), (Level::Warn, "no_optout", 1)]);
        // An unsubscribe line in the footer is already a way to opt out.
        campaign.footer = "Do not want these emails? {{ unsubscribe }}".into();
        assert_eq!(keys(&check(&campaign, &steps, None, &[])), vec![(Level::Warn, "no_personal", 1)]);
    }

    /// Ready chains in every language and for each goal: three emails,
    /// reminder delays of at least two days, and the only thing in them that
    /// stops the launch is the places for the person's words. No email
    /// trips over its own check: no spam words, no shouting, no
    /// variable without a fallback word where it may be missing.
    #[test]
    fn ready_chains_pass_their_own_check() {
        let (store, mut campaign) = stand();
        campaign.target_url = "https://fornax.test/vin".into();
        let folk = people(&store, &campaign, &[("olga@blog.test", "", ""), ("petr@shop.test", "Petr", "Acme")]);
        for (locale, _) in crate::i18n::available() {
            let dict = crate::i18n::dictionary(locale);
            for goal in crate::store::outreach::GOALS.iter().filter(|goal| **goal != "plain") {
                let steps: Vec<Step> = (1..=3)
                    .map(|n| Step {
                        delay_days: dict.get(&format!("chain_{goal}_{n}_days")).and_then(|days| days.parse().ok()).unwrap_or(0),
                        ..step(n, &dict[&format!("chain_{goal}_{n}_subject")], &dict[&format!("chain_{goal}_{n}_body")])
                    })
                    .collect();
                assert!(steps.iter().all(|step| !step.body.trim().is_empty()), "{locale} {goal}: no email");
                assert!(steps[0].delay_days == 0 && steps[1].delay_days >= 2 && steps[2].delay_days > steps[1].delay_days, "{locale} {goal}: delays");
                let found = check(&campaign, &steps, None, &folk);
                let other: Vec<&Finding> = found.iter().filter(|finding| finding.key != "blank").collect();
                assert!(other.is_empty(), "{locale} {goal}: {other:?}");
                // Every chain has a place for one's own words: without it the email would be about nothing.
                assert!(found.iter().any(|finding| finding.key == "blank" && finding.level == Level::Bad), "{locale} {goal}: no places for one's own words");
            }
            assert!(!dict.contains_key("chain_plain_1_body"));
        }
    }

    /// A measurement: a full campaign is five thousand recipients with their own fields and
    /// a chain of eight emails. The check runs every time the campaign screen opens
    /// and must fit in a fraction of a second.
    #[test]
    fn checking_a_full_campaign_is_fast() {
        let (_, campaign) = stand();
        let folk: Vec<Prospect> = (0..5000)
            .map(|n| Prospect {
                id: n,
                domain: format!("firm{n}.test"),
                email: format!("ivan{n}@firm{n}.test"),
                name: if n % 3 == 0 { String::new() } else { format!("Ivan {n}") },
                vars: format!(r#"{{"company": "Firm {n}", "city": "Austin", "position": "director", "phone": "+1 512 555 0100"}}"#),
                ..blank()
            })
            .collect();
        let steps: Vec<Step> = (1..=8).map(|n| step(n, "A question about {{company}}", &format!("{GOOD} {{{{position}}}} {{{{city}}}} {{{{name}}}}"))).collect();
        let started = std::time::Instant::now();
        let found = check(&campaign, &steps, None, &folk);
        let spent = started.elapsed();
        // Every third has no name, and that is said about each of the eight emails.
        let lack: Vec<&str> = found.iter().filter(|finding| finding.key == "some_lack").map(|finding| finding.detail.as_str()).collect();
        assert_eq!(lack, vec!["name · 1667 / 5000"; 8]);
        // The threshold has a big margin for a busy machine: usually it is a few milliseconds.
        assert!(spent.as_millis() < 700, "the check took {spent:?}");
    }

    #[test]
    fn an_email_with_phrase_variants_is_counted_by_the_substitution_itself() {
        let (store, campaign) = stand();
        let folk = people(&store, &campaign, &[("olga@blog.test", "Olga", ""), ("petr@shop.test", "", ""), ("ira@news.test", "", ""), ("oleg@site.test", "", "")]);
        let lacks = |steps: &[Step], folk: &[Prospect]| -> Vec<(&'static str, String)> {
            check(&campaign, steps, None, folk)
                .into_iter()
                .filter(|finding| ["some_lack", "nobody_has"].contains(&finding.key))
                .map(|finding| (finding.key, finding.detail))
                .collect()
        };

        // Single braces without a bar are just text: the count with them is the same as without.
        let plain = [step(1, "A question about {{domain}}", &format!("{GOOD} {{{{position}}}} will appreciate it, {{{{name}}}}."))];
        let braced = [step(1, "A question about {{domain}}", &format!("{GOOD} Code {{abc}}. {{{{position}}}} will appreciate it, {{{{name}}}}."))];
        assert_eq!(lacks(&plain, &folk), vec![("nobody_has", "position · 4 / 4".to_string()), ("some_lack", "name · 3 / 4".to_string())]);
        assert_eq!(lacks(&braced, &folk), lacks(&plain, &folk));

        // A variable inside a variant is needed only by those that variant
        // fell to: the others get the email and do not count.
        let emails: Vec<String> = (0..40).map(|n| format!("lead{n}@firm{n}.test")).collect();
        let rows: Vec<(&str, &str, &str)> = emails.iter().map(|email| (email.as_str(), "", "")).collect();
        let nameless = people(&store, &campaign, &rows);
        let spin = [step(1, "A question about {{domain}}", "{Hello, {{name}}|Good afternoon}! I am writing about {{domain}}: we check cars by VIN in batches and could show you on your own examples.")];
        let found = lacks(&spin, &nameless);
        assert_eq!(found.len(), 1, "{found:?}");
        let count: usize = found[0].1.trim_start_matches("name · ").split(' ').next().unwrap().parse().unwrap();
        assert!(found[0].0 == "some_lack" && count > 0 && count < 40, "{found:?}");
    }

    fn blank() -> Prospect {
        Prospect {
            id: 0,
            campaign_id: 1,
            domain: String::new(),
            email: String::new(),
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
        }
    }

    #[test]
    fn a_manual_step_and_the_comeback_email_are_checked_their_own_way() {
        let (store, campaign) = stand();
        let folk = people(&store, &campaign, &[("olga@blog.test", "Olga", "")]);
        let call = Step { kind: "call".into(), ..step(2, "", "") };
        let back = Step { position: 0, delay_days: 60, ..step(0, "", "Is now a good time, {{name}}? [fill in: your offer]") };
        let steps = vec![step(1, "A question about {{domain}}", GOOD), call];
        // A call without a note is not "too short"; a comeback email with a place for one's own words is trouble, like any email.
        assert_eq!(keys(&check(&campaign, &steps, Some(&back), &folk)), vec![(Level::Bad, "blank", 0)]);
    }
}
