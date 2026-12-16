// SPDX-License-Identifier: AGPL-3.0-only
//! Audit log: who, what, on what and from where.
//!
//! In an installation where several people use the mail, the first question
//! after any trouble is "who did this". The log answers it with
//! one line per action. It is written where the action happened
//! (`note`) and never edited; the administrator reads it in the console.
//!
//! The address a person came from is unknown to the handler and should not
//! be known: the shared request layer (`scope`) puts it here, as it puts the language into
//! `i18n`. Otherwise every handler would have to drag headers along for
//! one log line, and one day forget.

use crate::store::Store;
use crate::store::users::User;

tokio::task_local! {
    static CLIENT: String;
}

/// Runs a request handler, remembering which address it came from.
pub async fn scope<F: std::future::Future>(ip: String, work: F) -> F::Output {
    CLIENT.scope(ip, work).await
}

/// The current request's address. Outside a request (background work) it is empty.
pub fn ip() -> String {
    CLIENT.try_with(|ip| ip.clone()).unwrap_or_default()
}

/// Actions by group: that is how they are filtered in the console. The action name is also
/// the dictionary key (`audit_<name>`); an action that is not here will not get into the log:
/// a typo in a name must fail in tests, not quietly land as
/// a line nobody will find.
pub const GROUPS: &[(&str, &[&str])] = &[
    (
        "access",
        &[
            "login",
            "login_passkey",
            "login_sso",
            "login_failed",
            "logout",
            "password_changed",
            "totp_on",
            "totp_off",
            "sessions_closed",
            "passkey_added",
            "passkey_dropped",
            "sso_linked",
            "sso_unlinked",
        ],
    ),
    ("people", &["person_created", "person_reset", "person_totp_off", "person_disabled", "person_enabled", "person_deleted"]),
    ("directory", &["directory_added", "directory_changed", "directory_dropped", "directory_imported", "directory_people"]),
    ("boxes", &["box_added", "box_removed", "box_password", "access_granted", "access_revoked"]),
    (
        "keys",
        &["key_created", "key_dropped", "hook_created", "hook_dropped", "hook_rotated", "oauth_app_saved", "oauth_app_dropped", "cal_feed_made", "cal_feed_dropped"],
    ),
    ("mail", &["mail_purged", "trash_emptied", "kept_swept"]),
    (
        "agents",
        &[
            "agent_created",
            "agent_changed",
            "agent_revoked",
            "agent_waiting",
            "agent_sent",
            "agent_approved",
            "agent_rejected",
            "agent_drafted",
            "agent_organized",
            "agent_outreach",
            "agent_mailings",
            "agent_organizer",
            "agent_replay",
            "agents_policy",
        ],
    ),
    (
        "hosting",
        &["hosting_set", "brand_set", "hosting_key", "hosting_mailbox_added", "hosting_mailbox_changed", "hosting_mailbox_removed", "hosting_mailbox_refused"],
    ),
    ("sending", &["issue_sent", "campaign_started", "campaign_stopped", "campaign_shared", "link_set", "link_dropped"]),
    (
        "system",
        &["setup_done", "public_url_set", "backup_made", "backup_downloaded", "keep_changed", "av_set", "av_dropped", "files_block", "sso_set", "sso_dropped", "license_set", "license_trial", "license_issued", "license_sent"],
    ),
];

/// A group's actions, for filtering. An unknown group gives nothing: filtering by it
/// finds nothing rather than showing everything.
pub fn actions_of(group: &str) -> Vec<String> {
    GROUPS.iter().find(|(name, _)| *name == group).map(|(_, actions)| actions.iter().map(|a| a.to_string()).collect()).unwrap_or_default()
}

/// Whether the log knows such an action.
pub fn known(action: &str) -> bool {
    GROUPS.iter().any(|(_, actions)| actions.contains(&action))
}

/// Records a person's action. A failed write goes to the server log: the
/// action is already done, and it must not be undone because of the log.
pub fn note(store: &Store, who: Option<&User>, action: &'static str, target: &str, detail: &str) {
    debug_assert!(known(action), "the log does not know the action '{action}'");
    let (user_id, actor) = match who {
        Some(user) => (Some(user.id), user.login.as_str()),
        None => (None, ""),
    };
    if let Err(e) = store.audit_add(user_id, actor, action, target, detail, &ip()) {
        tracing::warn!("audit log: entry '{action}' not written: {e:#}");
    }
}

/// The same on behalf of the installation: done not by a person but by the installation itself
/// (erased emails by a retention term).
pub fn note_system(store: &Store, action: &'static str, target: &str, detail: &str) {
    debug_assert!(known(action), "the log does not know the action '{action}'");
    if let Err(e) = store.audit_add(None, "mailrust", action, target, detail, "") {
        tracing::warn!("audit log: entry '{action}' not written: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_action_has_words_in_every_language() {
        for (locale, _) in crate::i18n::available() {
            let dict = crate::i18n::dictionary(locale);
            for (group, actions) in GROUPS {
                assert!(dict.get(&format!("audit_group_{group}")).is_some_and(|w| !w.is_empty()), "{locale}: no words for group {group}");
                for action in *actions {
                    assert!(dict.get(&format!("audit_{action}")).is_some_and(|w| !w.is_empty()), "{locale}: no words for action {action}");
                }
            }
        }
    }

    #[test]
    fn actions_do_not_repeat_and_a_group_expands_into_a_list() {
        let mut seen = std::collections::HashSet::new();
        for (_, actions) in GROUPS {
            for action in *actions {
                assert!(seen.insert(*action), "action {action} is in two groups");
            }
        }
        assert_eq!(actions_of("people").len(), 6);
        assert!(actions_of("zzz").is_empty());
        assert!(known("login") && !known("zzz"));
    }

    #[tokio::test]
    async fn the_request_address_is_seen_only_inside_the_request() {
        assert_eq!(ip(), "");
        let seen = scope("203.0.113.7".to_string(), async { ip() }).await;
        assert_eq!(seen, "203.0.113.7");
        assert_eq!(ip(), "");
    }
}
