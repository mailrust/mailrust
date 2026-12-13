// SPDX-License-Identifier: AGPL-3.0-only
//! Mail sorting rules.
//!
//! A rule is one condition and several actions: "emails from the bank:
//! mark read and move to the archive". A builder with "AND / OR" and
//! brackets is deliberately absent: even those who asked for it do not use it.
//! Something more complex needs a second rule.
//!
//! Rules apply to new emails after sync, not when the list is shown:
//! an email must be in place before anyone looks at it.

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use super::Store;

/// Which email field a rule looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    From,
    To,
    Subject,
    Body,
    /// Whether there are attachments. The condition value is not used.
    Attachment,
}

impl Field {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "to" => Self::To,
            "subject" => Self::Subject,
            "body" => Self::Body,
            "attachment" => Self::Attachment,
            _ => Self::From,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::From => "from",
            Self::To => "to",
            Self::Subject => "subject",
            Self::Body => "body",
            Self::Attachment => "attachment",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    /// The selection conditions. An empty list means "matches nothing".
    pub conditions: Vec<Condition>,
    /// Whether all conditions must match or any one is enough.
    pub match_all: bool,
    pub act_read: bool,
    pub act_flag: bool,
    pub act_label: Option<i64>,
    /// Where to move: `archive`, `junk`, `trash`. Empty means leave it.
    pub act_move: String,
    /// Which address to forward the email to. Empty means do not forward.
    pub act_forward: String,
    /// Which template to reply to the sender with.
    pub act_reply: Option<i64>,
}

/// One condition of a rule.
#[derive(Debug, Clone)]
pub struct Condition {
    pub field: Field,
    /// `contains`, `equals`, `starts`, `ends`, `not_contains`.
    pub op: String,
    pub value: String,
}

impl Condition {
    /// Whether an email fits this condition.
    ///
    /// The comparison is always case-insensitive: a person writes a condition the way
    /// they remember it, not the way it stands in the email header.
    pub fn matches(&self, from: &str, to: &str, subject: &str, body: &str, has_files: bool) -> bool {
        if self.field == Field::Attachment {
            return has_files;
        }

        let haystack = match self.field {
            Field::From => from,
            Field::To => to,
            Field::Subject => subject,
            Field::Body => body,
            Field::Attachment => return has_files,
        }
        .to_lowercase();

        let needle = self.value.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }

        match self.op.as_str() {
            // "From" comes as a "name address" string. A person who wrote
            // "equals bank@bank.ru" means the address: earlier such a
            // rule did not fire on a single email with a sender name.
            "equals" => {
                haystack.trim() == needle
                    || (self.field == Field::From && haystack.split_whitespace().last() == Some(needle.as_str()))
            }
            "starts" => haystack.trim_start().starts_with(&needle),
            "ends" => haystack.trim_end().ends_with(&needle),
            // "Does not contain" is the only condition that also fits
            // an empty field: emails without a subject must fall under
            // "subject does not contain invoice".
            "not_contains" => !haystack.contains(&needle),
            _ => haystack.contains(&needle),
        }
    }
}

impl Rule {
    /// Whether an email fits the rule as a whole.
    ///
    /// A rule without conditions matches nothing: otherwise it would apply to
    /// all mail at once: the most expensive mistake that can be made here.
    pub fn matches(&self, from: &str, to: &str, subject: &str, body: &str, has_files: bool) -> bool {
        if self.conditions.is_empty() {
            return false;
        }

        if self.match_all {
            self.conditions
                .iter()
                .all(|c| c.matches(from, to, subject, body, has_files))
        } else {
            self.conditions
                .iter()
                .any(|c| c.matches(from, to, subject, body, has_files))
        }
    }

    /// Whether the rule blocks this address: the single condition "from
    /// equals the address" and a move to spam.
    ///
    /// A separate "blacklist" table is deliberately absent: a block is a
    /// rule, it is visible in the common rule list and is removed there.
    pub fn blocks(&self, address: &str) -> bool {
        self.act_move == "junk"
            && self.conditions.len() == 1
            && self.conditions[0].field == Field::From
            && self.conditions[0].op == "equals"
            && self.conditions[0].value.trim().eq_ignore_ascii_case(address.trim())
    }

    /// Whether the rule does anything at all. An empty rule only confuses:
    /// it is in the list, fires and changes nothing.
    pub fn has_action(&self) -> bool {
        self.act_read
            || self.act_flag
            || self.act_label.is_some()
            || !self.act_move.is_empty()
            || !self.act_forward.is_empty()
            || self.act_reply.is_some()
    }

    /// Whether the rule changes something in the emails themselves: flags, label, place.
    /// Only that can be applied to mail that already arrived: forwarding and
    /// replying to year-old emails is not allowed.
    pub fn files_mail(&self) -> bool {
        self.act_read || self.act_flag || self.act_label.is_some() || !self.act_move.is_empty()
    }
}

/// A rule in the form it comes from the form.
#[derive(Debug, Clone, Default)]
pub struct NewRule {
    pub name: String,
    /// The conditions in the order the person filled them in.
    pub conditions: Vec<(String, String, String)>,
    pub match_all: bool,
    pub act_read: bool,
    pub act_flag: bool,
    pub act_label: Option<i64>,
    pub act_move: String,
    pub act_forward: String,
    pub act_reply: Option<i64>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Brings an operation to a known one: a foreign value from the form must not
/// silently turn into "contains" after saving.
fn normal_op(raw: &str) -> String {
    match raw {
        "equals" | "starts" | "ends" | "not_contains" => raw.to_string(),
        _ => "contains".to_string(),
    }
}

/// Loads conditions for already read rules in one query.
///
/// With a separate query per rule it would be a dozen database calls for
/// every email during mail sorting.
fn load_conditions(conn: &rusqlite::Connection, rules: &mut [Rule]) -> rusqlite::Result<()> {
    if rules.is_empty() {
        return Ok(());
    }

    let places = rules.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT rule_id, field, op, value FROM rule_conditions
         WHERE rule_id IN ({places}) ORDER BY rule_id, sort_order, id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let ids: Vec<i64> = rules.iter().map(|r| r.id).collect();
    let refs: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();

    let rows = stmt.query_map(refs.as_slice(), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            Condition {
                field: Field::parse(&row.get::<_, String>(1)?),
                op: row.get(2)?,
                value: row.get(3)?,
            },
        ))
    })?;

    for row in rows {
        let (rule_id, condition) = row?;
        if let Some(rule) = rules.iter_mut().find(|r| r.id == rule_id) {
            rule.conditions.push(condition);
        }
    }
    Ok(())
}

/// A rule's conditions and name from the form, checked. One check for both
/// a new rule and an edited one.
fn checked(rule: &NewRule) -> Result<(Vec<(Field, String, String)>, String)> {
    // Empty form rows are dropped: the person left three fields and
    // filled in one: that is one condition, not three.
    let conditions: Vec<(Field, String, String)> = rule
        .conditions
        .iter()
        .map(|(field, op, value)| (Field::parse(field), normal_op(op), value.trim().to_string()))
        .filter(|(field, _, value)| *field == Field::Attachment || !value.is_empty())
        .collect();

    anyhow::ensure!(!conditions.is_empty(), crate::i18n::told("told_rule_conditions"));
    anyhow::ensure!(
        matches!(rule.act_move.as_str(), "" | "archive" | "junk" | "trash"),
        "unknown rule folder: {}",
        rule.act_move
    );
    // The forwarding address is one and looks like an address: emails will go there by themselves,
    // and a typo here sends someone's mail who knows where.
    let forward = rule.act_forward.trim();
    anyhow::ensure!(
        forward.is_empty()
            || (forward.matches('@').count() == 1
                && !forward.contains(char::is_whitespace)
                && !forward.contains([',', ';', '<', '>'])
                && forward.rsplit('@').next().is_some_and(|domain| domain.contains('.'))),
        crate::i18n::told("told_address")
    );

    let name = if rule.name.trim().is_empty() {
        let (field, _, value) = &conditions[0];
        let more = if conditions.len() > 1 {
            format!(" +{}", conditions.len() - 1)
        } else {
            String::new()
        };
        format!("{} → {}{}", field.as_str(), value, more)
    } else {
        rule.name.trim().to_string()
    };

    Ok((conditions, name))
}

fn put_conditions(conn: &rusqlite::Connection, rule_id: i64, conditions: &[(Field, String, String)]) -> Result<()> {
    for (i, (field, op, value)) in conditions.iter().enumerate() {
        conn.execute(
            "INSERT INTO rule_conditions (rule_id, field, op, value, sort_order)
             VALUES (?1,?2,?3,?4,?5)",
            params![rule_id, field.as_str(), op, value, i as i64],
        )
        .context("cannot save the rule condition")?;
    }
    Ok(())
}

impl Store {
    pub fn create_rule(&self, user_id: i64, rule: &NewRule) -> Result<i64> {
        let (conditions, name) = checked(rule)?;

        self.with_conn(|conn| {
            let order: i64 = conn.query_row(
                "SELECT count(*) FROM rules WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?;

            // The field/op/value columns are left from the single condition. We write
            // the first from the list into them: old builds of the binary, if one
            // runs somewhere, will keep understanding the rule at least
            // halfway instead of seeing emptiness.
            let (first_field, first_op, first_value) = &conditions[0];
            conn.execute(
                "INSERT INTO rules (user_id, name, field, op, value, match_all,
                                    act_read, act_flag, act_label, act_move,
                                    sort_order, created_at, act_forward, act_reply)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    user_id,
                    name,
                    first_field.as_str(),
                    first_op,
                    first_value,
                    rule.match_all as i64,
                    rule.act_read as i64,
                    rule.act_flag as i64,
                    rule.act_label,
                    rule.act_move,
                    order,
                    now(),
                    rule.act_forward.trim().to_lowercase(),
                    rule.act_reply,
                ],
            )
            .context("cannot save the rule")?;

            let rule_id = conn.last_insert_rowid();
            put_conditions(conn, rule_id, &conditions)?;
            Ok(rule_id)
        })
    }

    /// Edits a rule: conditions and actions are replaced whole. The position in
    /// the list and "enabled" stay as they were.
    pub fn update_rule(&self, user_id: i64, id: i64, rule: &NewRule) -> Result<()> {
        let (conditions, name) = checked(rule)?;

        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let (first_field, first_op, first_value) = &conditions[0];
            let changed = tx.execute(
                "UPDATE rules SET name = ?1, field = ?2, op = ?3, value = ?4, match_all = ?5,
                                  act_read = ?6, act_flag = ?7, act_label = ?8, act_move = ?9,
                                  act_forward = ?12, act_reply = ?13
                 WHERE id = ?10 AND user_id = ?11",
                params![
                    name,
                    first_field.as_str(),
                    first_op,
                    first_value,
                    rule.match_all as i64,
                    rule.act_read as i64,
                    rule.act_flag as i64,
                    rule.act_label,
                    rule.act_move,
                    id,
                    user_id,
                    rule.act_forward.trim().to_lowercase(),
                    rule.act_reply,
                ],
            )?;
            // Someone else's or an erased rule: an id from the form proves nothing.
            anyhow::ensure!(changed == 1, crate::i18n::told("told_no_rule"));

            tx.execute("DELETE FROM rule_conditions WHERE rule_id = ?1", params![id])?;
            put_conditions(&tx, id, &conditions)?;
            tx.commit()?;
            Ok(())
        })
    }

    /// One of the person's rules, for the edit form.
    pub fn get_rule(&self, user_id: i64, id: i64) -> Result<Option<Rule>> {
        Ok(self.list_rules(user_id)?.into_iter().find(|rule| rule.id == id))
    }

    /// The active block of this address, if there is one.
    pub fn block_rule(&self, user_id: i64, address: &str) -> Result<Option<i64>> {
        Ok(self
            .list_rules(user_id)?
            .into_iter()
            .find(|rule| rule.enabled && rule.blocks(address))
            .map(|rule| rule.id))
    }

    /// Blocks a sender: their emails will go straight to spam.
    ///
    /// The same rule is not created a second time; a disabled one is enabled: the person
    /// pressed "block" and expects the block to work.
    pub fn block_sender(&self, user_id: i64, address: &str) -> Result<i64> {
        let address = address.trim().to_lowercase();
        anyhow::ensure!(address.contains('@'), crate::i18n::told("told_address"));

        if let Some(rule) = self.list_rules(user_id)?.into_iter().find(|rule| rule.blocks(&address)) {
            if !rule.enabled {
                self.toggle_rule(user_id, rule.id)?;
            }
            return Ok(rule.id);
        }

        self.create_rule(
            user_id,
            &NewRule {
                conditions: vec![("from".into(), "equals".into(), address)],
                match_all: true,
                act_move: "junk".into(),
                ..NewRule::default()
            },
        )
    }

    /// Removes an address block. Returns whether there was anything to remove.
    pub fn unblock_sender(&self, user_id: i64, address: &str) -> Result<bool> {
        let rules: Vec<i64> = self
            .list_rules(user_id)?
            .into_iter()
            .filter(|rule| rule.blocks(address))
            .map(|rule| rule.id)
            .collect();
        for id in &rules {
            self.delete_rule(user_id, *id)?;
        }
        Ok(!rules.is_empty())
    }

    pub fn list_rules(&self, user_id: i64) -> Result<Vec<Rule>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, enabled, match_all,
                        act_read, act_flag, act_label, act_move, act_forward, act_reply
                 FROM rules WHERE user_id = ?1 ORDER BY sort_order, id",
            )?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok(Rule {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    enabled: row.get::<_, i64>(2)? != 0,
                    conditions: Vec::new(),
                    match_all: row.get::<_, i64>(3)? != 0,
                    act_read: row.get::<_, i64>(4)? != 0,
                    act_flag: row.get::<_, i64>(5)? != 0,
                    act_label: row.get(6)?,
                    act_move: row.get(7)?,
                    act_forward: row.get(8)?,
                    act_reply: row.get(9)?,
                })
            })?;
            let mut list = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            load_conditions(conn, &mut list)?;
            Ok(list)
        })
    }

    /// The mailbox owner's rules: they are applied to their mail.
    pub fn rules_for_account(&self, account_id: i64) -> Result<Vec<Rule>> {
        let owner: Option<i64> = self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT user_id FROM accounts WHERE id = ?1",
                    params![account_id],
                    |row| row.get(0),
                )
                .optional()?)
        })?;

        match owner {
            Some(user_id) => Ok(self
                .list_rules(user_id)?
                .into_iter()
                .filter(|r| r.enabled && r.has_action())
                .collect()),
            None => Ok(Vec::new()),
        }
    }

    pub fn delete_rule(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "DELETE FROM rules WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    pub fn toggle_rule(&self, user_id: i64, id: i64) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE rules SET enabled = 1 - enabled WHERE id = ?1 AND user_id = ?2",
                params![id, user_id],
            )?;
            Ok(())
        })
    }

    /// Whether the rule replied to this address in the last day.
    pub fn rule_replied(&self, rule_id: i64, address: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM rule_replies WHERE rule_id = ?1 AND address = ?2 AND at > ?3",
                    params![rule_id, address.trim().to_lowercase(), now() - 86_400],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
    }

    pub fn mark_rule_replied(&self, rule_id: i64, address: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO rule_replies (rule_id, address, at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (rule_id, address) DO UPDATE SET at = excluded.at",
                params![rule_id, address.trim().to_lowercase(), now()],
            )?;
            Ok(())
        })
    }

    /// The template text, for a rule that replies with it. Only one's own:
    /// a mailbox owner's rule will not reply with someone else's template.
    pub fn snippet_body(&self, user_id: i64, id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT body FROM snippets WHERE id = ?1 AND user_id = ?2",
                    params![id, user_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn cond(field: &str, op: &str, value: &str) -> Condition {
        Condition {
            field: Field::parse(field),
            op: op.to_string(),
            value: value.to_string(),
        }
    }

    fn rule(conditions: Vec<Condition>, match_all: bool) -> Rule {
        Rule {
            id: 1,
            name: "check".into(),
            enabled: true,
            conditions,
            match_all,
            act_read: true,
            act_flag: false,
            act_label: None,
            act_move: String::new(),
            act_forward: String::new(),
            act_reply: None,
        }
    }

    #[test]
    fn all_conditions_must_match() {
        let r = rule(
            vec![cond("from", "contains", "ivanov"), cond("subject", "contains", "invoice")],
            true,
        );
        assert!(r.matches("ivanov@mail.ru", "", "Invoice No. 7", "", false), "both conditions matched");
        assert!(!r.matches("petrov@mail.ru", "", "Invoice No. 7", "", false), "the first did not match");
        assert!(!r.matches("ivanov@mail.ru", "", "Contract", "", false), "the second did not match");
    }

    #[test]
    fn any_condition_is_enough() {
        let r = rule(
            vec![cond("from", "contains", "ivanov"), cond("subject", "contains", "invoice")],
            false,
        );
        assert!(r.matches("petrov@mail.ru", "", "Invoice No. 7", "", false), "the second matched");
        assert!(!r.matches("petrov@mail.ru", "", "Contract", "", false), "none matched");
    }

    #[test]
    fn a_rule_without_conditions_matches_nothing() {
        // Otherwise it would apply to all mail at once: the most expensive
        // mistake that can be made here.
        assert!(!rule(vec![], true).matches("a@b.c", "", "subject", "text", true));
    }

    #[test]
    fn the_sender_matches_by_address_not_by_the_whole_string_with_the_name() {
        // This is how the sender comes into a rule: "name address".
        let exact = rule(vec![cond("from", "equals", "Bank@Bank.ru")], true);
        assert!(exact.matches("Point Bank bank@bank.ru", "", "", "", false));
        assert!(exact.matches("bank@bank.ru", "", "", "", false), "an email without a sender name");
        // A similar address is a different address.
        assert!(!exact.matches("Bank mybank@bank.ru", "", "", "", false));
        assert!(!exact.matches("Bank bank@bank.ru.evil.test", "", "", "", false));
        // For the other fields "equals" still means the whole string.
        let subject = rule(vec![cond("subject", "equals", "invoice")], true);
        assert!(subject.matches("", "", "Invoice", "", false));
        assert!(!subject.matches("", "", "New invoice", "", false));
    }

    #[test]
    fn a_block_is_a_rule_of_one_kind() {
        let mut block = rule(vec![cond("from", "equals", "spam@shop.test")], true);
        block.act_move = "junk".into();
        assert!(block.blocks("Spam@Shop.test"));
        assert!(!block.blocks("other@shop.test"));

        // The same condition but to the archive is not a block.
        let mut filing = block.clone();
        filing.act_move = "archive".into();
        assert!(!filing.blocks("spam@shop.test"));
        // Two conditions make an ordinary rule; it cannot be removed by "unblock".
        let mut wide = block.clone();
        wide.conditions.push(cond("subject", "contains", "discount"));
        assert!(!wide.blocks("spam@shop.test"));
    }

    #[test]
    fn a_rule_is_edited_whole_and_only_by_its_owner() {
        use crate::store::models::Role;
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();
        let other = store.create_user("guest", "long-enough-pass", Role::User).unwrap();

        let id = store
            .create_rule(user, &NewRule {
                conditions: vec![("from".into(), "contains".into(), "bank".into()), ("subject".into(), "contains".into(), "invoice".into())],
                match_all: true,
                act_read: true,
                ..NewRule::default()
            })
            .unwrap();

        let fresh = NewRule {
            conditions: vec![("subject".into(), "starts".into(), "re:".into())],
            match_all: false,
            act_flag: true,
            act_move: "archive".into(),
            ..NewRule::default()
        };
        assert!(store.update_rule(other, id, &fresh).is_err(), "someone else's rule cannot be edited");
        store.update_rule(user, id, &fresh).unwrap();

        let rule = store.get_rule(user, id).unwrap().unwrap();
        assert_eq!(rule.conditions.len(), 1);
        assert_eq!((rule.conditions[0].field, rule.conditions[0].op.as_str()), (Field::Subject, "starts"));
        assert_eq!((rule.match_all, rule.act_read, rule.act_flag, rule.act_move.as_str()), (false, false, true, "archive"));
        assert!(rule.enabled, "an enabled one stays enabled");
        // An edit without conditions is rejected, and the previous rule stays intact.
        assert!(store.update_rule(user, id, &NewRule::default()).is_err());
        assert_eq!(store.get_rule(user, id).unwrap().unwrap().conditions.len(), 1);
    }

    #[test]
    fn a_block_does_not_multiply_and_is_removed() {
        use crate::store::models::Role;
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("test", "long-enough-pass", Role::Admin).unwrap();

        let id = store.block_sender(user, " Spam@Shop.test ").unwrap();
        assert_eq!(store.block_sender(user, "spam@shop.test").unwrap(), id, "a second time, the same rule");
        assert_eq!(store.list_rules(user).unwrap().len(), 1);
        assert_eq!(store.block_rule(user, "SPAM@shop.test").unwrap(), Some(id));

        // A disabled block does not work, but a repeated "block" enables it.
        store.toggle_rule(user, id).unwrap();
        assert_eq!(store.block_rule(user, "spam@shop.test").unwrap(), None);
        assert_eq!(store.block_sender(user, "spam@shop.test").unwrap(), id);
        assert_eq!(store.block_rule(user, "spam@shop.test").unwrap(), Some(id));

        assert!(store.unblock_sender(user, "spam@shop.test").unwrap());
        assert!(!store.unblock_sender(user, "spam@shop.test").unwrap());
        assert!(store.list_rules(user).unwrap().is_empty());
        assert!(store.block_sender(user, "not an address").is_err());
    }

    #[test]
    fn new_comparisons_work_as_named() {
        let starts = rule(vec![cond("subject", "starts", "re:")], true);
        assert!(starts.matches("", "", "Re: email", "", false));
        assert!(!starts.matches("", "", "Answer Re: email", "", false));

        let ends = rule(vec![cond("from", "ends", "@bank.ru")], true);
        assert!(ends.matches("noreply@bank.ru", "", "", "", false));
        assert!(!ends.matches("noreply@bank.ru.spam.com", "", "", "", false));

        // "Does not contain" also fits an email with an empty field: newsletters without
        // a subject must fall under "subject does not contain invoice".
        let without = rule(vec![cond("subject", "not_contains", "invoice")], true);
        assert!(without.matches("", "", "Contract", "", false));
        assert!(without.matches("", "", "", "", false));
        assert!(!without.matches("", "", "Invoice No. 7", "", false));
    }

    #[test]
    fn a_rule_can_forward_and_reply_and_remembers_whom_it_replied_to() {
        let store = Store::open_in_memory().unwrap();
        let user = store.create_user("derek", "long-enough-pass", crate::store::models::Role::Admin).unwrap();
        let cond = || vec![("subject".to_string(), "contains".to_string(), "invoice".to_string())];

        // One forward is enough for the rule to count as doing something.
        let id = store
            .create_rule(user, &NewRule { name: "to accounting".into(), conditions: cond(), act_forward: " Buh@Example.test ".into(), ..Default::default() })
            .unwrap();
        let rule = store.get_rule(user, id).unwrap().unwrap();
        assert_eq!(rule.act_forward, "buh@example.test", "the address is stored clean");
        assert!(rule.has_action());
        // …but there is nothing to apply it to mail that already arrived with: it sorts nothing.
        assert!(!rule.files_mail());

        // A bad forwarding address does not create the rule.
        for bad in ["not an address", "a@b", "a b@c.test", "two@x.test, three@y.test"] {
            let made = store.create_rule(user, &NewRule { name: "x".into(), conditions: cond(), act_forward: bad.into(), ..Default::default() });
            assert!(made.is_err(), "{bad} accepted");
        }
        // A rule that both sorts and replies.
        let both = store
            .create_rule(user, &NewRule { name: "requests".into(), conditions: cond(), act_move: "archive".into(), act_read: true, ..Default::default() })
            .unwrap();
        assert!(store.get_rule(user, both).unwrap().unwrap().files_mail());

        // Whom the rule replied to is remembered for a day, regardless of case.
        assert!(!store.rule_replied(id, "client@x.test").unwrap());
        store.mark_rule_replied(id, " Client@X.test ").unwrap();
        assert!(store.rule_replied(id, "client@x.test").unwrap());
        assert!(!store.rule_replied(id, "other@x.test").unwrap());
        assert!(!store.rule_replied(both, "client@x.test").unwrap(), "each rule has its own count");
        // A day passed: one may reply again.
        store.with_conn(|c| { c.execute("UPDATE rule_replies SET at = at - 90000", [])?; Ok(()) }).unwrap();
        assert!(!store.rule_replied(id, "client@x.test").unwrap());

        // The rule was deleted: its memory went too.
        store.delete_rule(user, id).unwrap();
        let left: i64 = store.with_conn(|c| Ok(c.query_row("SELECT count(*) FROM rule_replies", [], |r| r.get(0))?)).unwrap();
        assert_eq!(left, 0);
    }
}
