//! Periodic matching algorithm.
//!
//! ## Layout (#497, #607)
//!
//! - **Pure policy** (unit-tested here): [`is_group_matchable`],
//!   [`same_match_group`], [`existing_match_action`], [`rematch_reason_for`],
//!   [`notifies_users`].
//! - **SQL** lives in [`MatchRepository`]. One set-based query finds every
//!   mutual edge that needs work, so the number of queries in a pass does not
//!   grow with the inventory.
//! - **This module** acts on the result:
//!
//! ```text
//! for each pair (A, B) in group G where, oldest WANT first,
//!   A WANTs something B TRADEs, and B WANTs something A TRADEs,
//!   and no active or COMPLETED match exists:
//!     insert a PENDING match, or reopen the REJECTED/CANCELLED one,
//!     and notify both users unless it was REJECTED
//! ```

use crate::notifications::{self, WebPushSender};
use crate::repositories::match_::{
    MatchCandidate, MatchRepository, REMATCH_REASON_AFTER_CANCELLED, REMATCH_REASON_AFTER_REJECTED,
    REMATCHABLE_STATUSES,
};
use crate::repositories::push_subscription::PushSubscriptionRepository;
use crate::repositories::user::UserRepository;
use sqlx::PgPool;
use std::time::Duration;
use tokio::task::JoinSet;

/// A candidate query that takes longer than this is cancelled, and the pass
/// fails (#610).
const CANDIDATE_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Pure matching decisions (unit-tested)
//
// Policy mirrors of SQL filters (ADR 0001) and insert-vs-reopen (ADR 0012).
// SQL is the runtime source of truth; these helpers pin the rules cheaply.
// ---------------------------------------------------------------------------

/// ADR 0001: merchandise with a NULL or empty group is not matchable.
///
/// Mirrors the `matchable_merch` step of the matcher query.
#[inline]
pub fn is_group_matchable(group_name: Option<&str>) -> bool {
    matches!(group_name, Some(g) if !g.is_empty())
}

/// Two rows share a matchable group only when both have the same non-null,
/// non-empty `(event_id, group_name)`.
#[inline]
pub fn same_match_group(
    event_a: i32,
    group_a: Option<&str>,
    event_b: i32,
    group_b: Option<&str>,
) -> bool {
    if !is_group_matchable(group_a) || !is_group_matchable(group_b) {
        return false;
    }
    event_a == event_b && group_a == group_b
}

/// How the matcher treats an existing match row for a rediscovered mutual
/// edge (same pair + group). ADR 0012: reopen terminal; never insert a
/// second row for active/COMPLETED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingMatchAction {
    /// No row — insert a new PENDING match.
    Insert,
    /// REJECTED / CANCELLED — reopen the same id to PENDING.
    Reopen,
    /// Active (PENDING/OFFERED/ACCEPTED) or COMPLETED — leave alone.
    Skip,
}

/// Decide insert / reopen / skip for a rediscovered mutual edge.
///
/// `existing_status` is `None` when no row exists for the (pair, group).
///
/// The matcher's query applies the same [`REMATCHABLE_STATUSES`], so `Skip` is
/// only a safeguard there.
pub fn existing_match_action(existing_status: Option<&str>) -> ExistingMatchAction {
    match existing_status {
        None => ExistingMatchAction::Insert,
        Some(s) if REMATCHABLE_STATUSES.contains(&s) => ExistingMatchAction::Reopen,
        Some(_) => ExistingMatchAction::Skip,
    }
}

/// SYSTEM message reason when reopening a terminal match, if applicable.
pub fn rematch_reason_for(prior_status: &str) -> Option<&'static str> {
    match prior_status {
        "REJECTED" => Some(REMATCH_REASON_AFTER_REJECTED),
        "CANCELLED" => Some(REMATCH_REASON_AFTER_CANCELLED),
        _ => None,
    }
}

/// Whether both users get a push when the match is inserted or reopened.
///
/// `existing_status` is `None` for a new match. A match that one of them
/// rejected comes back quietly (ADR 0020).
pub fn notifies_users(existing_status: Option<&str>) -> bool {
    existing_status != Some("REJECTED")
}

/// Run one matching pass.
///
/// Returns the number of PENDING rows newly created or reopened. Pushes are
/// sent in the background, so slow push endpoints do not stretch a pass.
pub async fn run_matching_algorithm(pool: &PgPool) -> Result<i32, String> {
    let mut pushes = JoinSet::new();
    let result = run_pass(pool, notifications::global_sender(), &mut pushes).await;
    pushes.detach_all();
    result
}

/// One pass that sends its pushes with `sender`, as tasks in `pushes`.
async fn run_pass(
    pool: &PgPool,
    sender: &'static WebPushSender,
    pushes: &mut JoinSet<()>,
) -> Result<i32, String> {
    let matches = MatchRepository::new(pool.clone());
    let mut matches_created = 0;

    let candidates = matches
        .list_match_candidates(CANDIDATE_QUERY_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    for candidate in &candidates {
        if apply_candidate(&matches, candidate).await? {
            matches_created += 1;
            let existing_status = candidate.terminal_match.as_ref().map(|(_, s)| s.as_str());
            if notifies_users(existing_status) {
                let (user_a, user_b) = (candidate.want_user_id, candidate.trade_user_id);
                pushes.spawn(notify_pair(pool.clone(), sender, user_a, user_b));
            }
        }
    }

    Ok(matches_created)
}

/// Insert or reopen the match for one candidate.
///
/// Returns `true` when a new PENDING was created or a terminal row reopened.
async fn apply_candidate(
    matches: &MatchRepository,
    candidate: &MatchCandidate,
) -> Result<bool, String> {
    let (user_a, user_b) = (candidate.want_user_id, candidate.trade_user_id);
    let existing = candidate.terminal_match.as_ref();

    match existing_match_action(existing.map(|(_, s)| s.as_str())) {
        ExistingMatchAction::Insert => {
            matches
                .insert_pending(user_a, user_b, candidate.event_id, &candidate.group_name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(true)
        }
        ExistingMatchAction::Reopen => {
            let Some((match_id, status)) = existing else {
                return Ok(false);
            };
            let Some(reason) = rematch_reason_for(status) else {
                return Ok(false);
            };
            matches
                .reopen_terminal(*match_id, status, reason)
                .await
                .map_err(|e| e.to_string())
        }
        ExistingMatchAction::Skip => Ok(false),
    }
}

/// Best-effort Web Push to both parties (ADR 0015). Never fails matching:
/// errors are logged here.
async fn notify_pair(pool: PgPool, sender: &'static WebPushSender, user_a: i32, user_b: i32) {
    let users = UserRepository::new(pool.clone());
    let push_subs = PushSubscriptionRepository::new(pool);

    // Missing user = vanished; other load errors logged (#266).
    let load = async |user_id: i32| match users.get_by_id(user_id).await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(
                error = %e,
                user_id,
                "match notification: failed to load user"
            );
            None
        }
    };

    let u1 = load(user_a).await;
    let u2 = load(user_b).await;
    if let (Some(u1), Some(u2)) = (u1, u2) {
        notifications::notify_user_of_match(&push_subs, sender, u1.id, &u2.username).await;
        notifications::notify_user_of_match(&push_subs, sender, u2.id, &u1.username).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifications::VapidConfig;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    // --- is_group_matchable (ADR 0001 null-group skip) ---

    #[test]
    fn null_group_is_not_matchable() {
        assert!(!is_group_matchable(None));
    }

    #[test]
    fn empty_group_is_not_matchable() {
        assert!(!is_group_matchable(Some("")));
    }

    #[test]
    fn named_group_is_matchable() {
        assert!(is_group_matchable(Some("Cards")));
        assert!(is_group_matchable(Some("G1")));
    }

    // --- same_match_group (group scoping) ---

    #[test]
    fn same_event_and_group_match() {
        assert!(same_match_group(1, Some("G"), 1, Some("G")));
    }

    #[test]
    fn different_group_same_event_do_not_match() {
        assert!(!same_match_group(1, Some("G1"), 1, Some("G2")));
    }

    #[test]
    fn same_group_name_different_event_do_not_match() {
        // group_name is only unique per event.
        assert!(!same_match_group(1, Some("Cards"), 2, Some("Cards")));
    }

    #[test]
    fn null_group_never_same_as_anything() {
        assert!(!same_match_group(1, None, 1, None));
        assert!(!same_match_group(1, None, 1, Some("G")));
        assert!(!same_match_group(1, Some("G"), 1, None));
    }

    // --- existing_match_action (dedup / rematch ADR 0012) ---

    #[test]
    fn no_existing_row_inserts() {
        assert_eq!(existing_match_action(None), ExistingMatchAction::Insert);
    }

    #[test]
    fn rejected_and_cancelled_reopen() {
        assert_eq!(
            existing_match_action(Some("REJECTED")),
            ExistingMatchAction::Reopen
        );
        assert_eq!(
            existing_match_action(Some("CANCELLED")),
            ExistingMatchAction::Reopen
        );
    }

    #[test]
    fn active_and_completed_skip() {
        for status in ["PENDING", "OFFERED", "ACCEPTED", "COMPLETED"] {
            assert_eq!(
                existing_match_action(Some(status)),
                ExistingMatchAction::Skip,
                "status {status} must skip"
            );
        }
    }

    #[test]
    fn unknown_status_skips_defensively() {
        assert_eq!(
            existing_match_action(Some("WEIRD")),
            ExistingMatchAction::Skip
        );
    }

    // --- rematch_reason_for ---

    #[test]
    fn every_rematchable_status_has_a_reason() {
        for status in REMATCHABLE_STATUSES {
            assert!(rematch_reason_for(status).is_some(), "status {status}");
        }
    }

    #[test]
    fn rematch_reasons_for_terminal_only() {
        assert_eq!(
            rematch_reason_for("REJECTED"),
            Some(REMATCH_REASON_AFTER_REJECTED)
        );
        assert_eq!(
            rematch_reason_for("CANCELLED"),
            Some(REMATCH_REASON_AFTER_CANCELLED)
        );
        assert_eq!(rematch_reason_for("PENDING"), None);
        assert_eq!(rematch_reason_for("COMPLETED"), None);
        assert_eq!(rematch_reason_for(""), None);
    }

    // --- notifies_users ---

    #[test]
    fn only_a_rejected_match_comes_back_without_a_push() {
        assert!(notifies_users(None));
        assert!(notifies_users(Some("CANCELLED")));
        assert!(!notifies_users(Some("REJECTED")));
    }

    /// Run one pass and return who was sent a push, sorted.
    async fn pushes_of_one_pass(
        pool: &PgPool,
        server: &MockServer,
        sender: &'static WebPushSender,
    ) -> Vec<String> {
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .mount(server)
            .await;
        let mut pushes = JoinSet::new();
        let changed = run_pass(pool, sender, &mut pushes).await.unwrap();
        assert_eq!(changed, 1, "the pass creates or reopens the match");
        pushes.join_all().await;

        let requests = server.received_requests().await.unwrap();
        let mut sent: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
        sent.sort();
        sent
    }

    #[sqlx::test]
    async fn new_and_cancelled_matches_push_but_rejected_ones_do_not(pool: PgPool) {
        // alice trades item 1 for item 2; bob the other way round.
        sqlx::raw_sql(
            "INSERT INTO users (id, username, uuid) VALUES (1, 'alice', 'a'), (2, 'bob', 'b');
             INSERT INTO events (id, name) VALUES (1, 'E');
             INSERT INTO merchandise (id, event_id, name, group_name)
             VALUES (1, 1, 'M1', 'G'), (2, 1, 'M2', 'G');
             INSERT INTO inventory (user_id, merch_id, status, quantity)
             VALUES (1, 1, 'TRADE', 1), (1, 2, 'WANT', 1),
                    (2, 2, 'TRADE', 1), (2, 1, 'WANT', 1);",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Public test keys from the web-push crate.
        let server = MockServer::start().await;
        let subscriptions = PushSubscriptionRepository::new(pool.clone());
        for (user_id, name) in [(1, "alice"), (2, "bob")] {
            subscriptions
                .upsert(
                    user_id,
                    &format!("{}/{name}", server.uri()),
                    "BGa4N1PI79lboMR_YrwCiCsgp35DRvedt7opHcf0yM3iOBTSoQYqQLwWxAfRKE6tsDnReWmhsImkhDF_DBdkNSU",
                    "EvcWjEgzr4rbvhfi3yds0A",
                    None,
                )
                .await
                .unwrap();
        }
        let sender: &'static WebPushSender =
            Box::leak(Box::new(WebPushSender::new(Some(VapidConfig {
                private_key: "IQ9Ur0ykXoHS9gzfYX0aBjy9lvdrjx_PFUXmie9YRcY".into(),
                subject: "mailto:test@ymatch.local".into(),
            }))));

        // The last step also checks that an earlier rejection does not silence
        // a match that has since been cancelled.
        let both = vec!["/alice".to_string(), "/bob".to_string()];
        let steps = [
            (None, both.clone()),
            (Some("REJECTED"), vec![]),
            (Some("CANCELLED"), both),
        ];
        for (ended_as, expected) in steps {
            if let Some(status) = ended_as {
                sqlx::query("UPDATE matches SET status = $1")
                    .bind(status)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let sent = pushes_of_one_pass(&pool, &server, sender).await;
            assert_eq!(sent, expected, "after {ended_as:?}");

            let status: String = sqlx::query_scalar("SELECT status FROM matches")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(status, "PENDING", "after {ended_as:?}");
        }
    }
}
