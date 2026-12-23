//! What users see as they trade: every action goes through the HTTP API, and
//! the matcher runs in between, as it does in production.

use super::{Inv, Merch, Rng, World, expected_edges};
use crate::common::*;
use backend::matching::run_matching_algorithm;
use serde_json::Value;
use std::collections::BTreeMap;

/// The current database state in the form [`expected_edges`] works on.
async fn load_world(pool: &PgPool) -> World {
    let merch: BTreeMap<i32, Merch> = sqlx::query_as::<_, (i32, i32, Option<String>, bool)>(
        "SELECT id, event_id, group_name, NOT is_deleted AND trade_enabled FROM merchandise",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(id, event_id, group, live)| {
        let merch = Merch {
            id,
            event_id,
            group,
            live,
        };
        (id, merch)
    })
    .collect();
    let inventory = sqlx::query_as::<_, (i32, i32, String, i32)>(
        "SELECT user_id, merch_id, status, quantity FROM inventory ORDER BY updated_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .enumerate()
    .map(|(age, (user, merch_id, status, quantity))| Inv {
        user,
        merch: merch[&merch_id].clone(),
        status,
        quantity,
        age: age as i32,
    })
    .collect();
    World {
        banned: sqlx::query_scalar("SELECT id FROM users WHERE is_banned")
            .fetch_all(pool)
            .await
            .unwrap(),
        inventory,
        matches: sqlx::query_as(
            "SELECT user1_id, user2_id, event_id, group_name, status FROM matches",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
        locked: sqlx::query_as(
            "SELECT p.user_id, mi.merch_id
             FROM matches m JOIN match_items mi ON mi.match_id = m.id
             CROSS JOIN LATERAL (VALUES (m.user1_id), (m.user2_id)) AS p(user_id)
             WHERE m.status IN ('OFFERED', 'ACCEPTED')",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
    }
}

async fn run_matcher(pool: &PgPool) -> i32 {
    run_matching_algorithm(pool).await.expect("matcher")
}

async fn post_status(pool: &PgPool, match_id: i64, user_id: i64, status: &str) -> StatusCode {
    let body = format!(r#"{{"userId": {user_id}, "status": "{status}"}}"#);
    let uri = format!("/api/v1/matches/{match_id}/status");
    post_json(pool, &uri, &body).await.status()
}

async fn apply_inventory(pool: &PgPool, match_id: i64, user_id: i64) -> StatusCode {
    let uri = format!("/api/v1/matches/{match_id}/apply-inventory");
    post_json(pool, &uri, &format!(r#"{{"userId": {user_id}}}"#))
        .await
        .status()
}

async fn set_banned(pool: &PgPool, admin_id: i64, user_id: i64, banned: bool) {
    let action = if banned { "ban" } else { "unban" };
    let uri = format!("/api/v1/admin/users/{user_id}/{action}?user_id={admin_id}");
    let status = post_json(pool, &uri, r#"{"reason": "test"}"#)
        .await
        .status();
    assert_eq!(status, StatusCode::OK, "{action}");
}

fn merch_ids(listed: &Value, field: &str) -> Vec<i64> {
    listed[field]
        .as_array()
        .map(|items| items.iter().map(|i| json_i64(i, "merchId")).collect())
        .unwrap_or_default()
}

/// Offer one of each: an item `user_id` gives and one they receive.
async fn offer_one_for_one(
    pool: &PgPool,
    match_id: i64,
    user_id: i64,
    partner_id: i64,
    (give, take): (i64, i64),
) -> StatusCode {
    let body = format!(
        r#"{{"userId": {user_id}, "items": [
            {{"merchId": {give}, "giverUserId": {user_id}, "quantity": 1}},
            {{"merchId": {take}, "giverUserId": {partner_id}, "quantity": 1}}
        ]}}"#
    );
    let uri = format!("/api/v1/matches/{match_id}/offer");
    post_json(pool, &uri, &body).await.status()
}

fn partner_of(listed: &Value, user_id: i64) -> i64 {
    let (user1, user2) = (json_i64(listed, "user1Id"), json_i64(listed, "user2Id"));
    if user1 == user_id { user2 } else { user1 }
}

/// The match `user_id` sees with `partner_id`, if any.
async fn seen_with(pool: &PgPool, user_id: i64, partner_id: i64) -> Option<Value> {
    let mut seen: Vec<Value> = list_user_matches(pool, user_id)
        .await
        .into_iter()
        .filter(|m| partner_of(m, user_id) == partner_id)
        .collect();
    assert!(seen.len() <= 1, "one match per partner and group");
    seen.pop()
}

async fn assert_both_see(pool: &PgPool, a: i64, b: i64, status: Option<&str>) -> Option<Value> {
    let seen = seen_with(pool, a, b).await;
    let other = seen_with(pool, b, a).await;
    for view in [&seen, &other] {
        let actual = view.as_ref().map(|m| m["status"].as_str().unwrap());
        assert_eq!(actual, status, "match between {a} and {b}");
    }
    seen
}

// --- Scenarios ---

/// A and B negotiate; C wants the same trade with A as B does. A's items are
/// held for B, so A and C are matched only once the negotiation ends.
async fn check_items_are_held(pool: &PgPool, label: &str, ending: &str) {
    let fx = setup_mutual_trade(pool, label, MutualTradeOptions::default()).await;
    let (a, b) = (fx.user1_id, fx.user2_id);
    run_matcher(pool).await;
    let ab = assert_both_see(pool, a, b, Some("PENDING")).await.unwrap();
    let ab_id = json_i64(&ab, "id");
    let items = (fx.merch_a_id, fx.merch_b_id);
    assert_eq!(
        offer_one_for_one(pool, ab_id, a, b, items).await,
        StatusCode::OK
    );

    let c = login_guest(pool, &format!("{label}-u3"), "tok3").await;
    set_inventory(pool, c, fx.merch_b_id, "TRADE", 1).await;
    set_inventory(pool, c, fx.merch_a_id, "WANT", 1).await;
    run_matcher(pool).await;
    assert_both_see(pool, a, c, None).await;
    assert_both_see(pool, a, b, Some("OFFERED")).await;

    if ending == "COMPLETED" {
        assert_eq!(
            post_status(pool, ab_id, b, "ACCEPTED").await,
            StatusCode::OK
        );
        run_matcher(pool).await;
        assert_both_see(pool, a, c, None).await;
    }

    assert_eq!(post_status(pool, ab_id, b, ending).await, StatusCode::OK);
    run_matcher(pool).await;
    assert_both_see(pool, a, c, Some("PENDING")).await;
    // A rejected match comes back; a completed one does not.
    let ab_after = if ending == "REJECTED" {
        "PENDING"
    } else {
        ending
    };
    assert_both_see(pool, a, b, Some(ab_after)).await;
}

#[sqlx::test]
async fn test_items_are_held_until_the_negotiation_is_rejected(pool: PgPool) {
    check_items_are_held(&pool, "held-reject", "REJECTED").await;
}

#[sqlx::test]
async fn test_items_are_held_until_the_trade_is_completed(pool: PgPool) {
    check_items_are_held(&pool, "held-complete", "COMPLETED").await;
}

/// Each rejection hides the match; the next pass brings the same one back,
/// marked as rejected before, while the inventories still fit.
#[sqlx::test]
async fn test_repeated_rejection_brings_the_same_match_back(pool: PgPool) {
    let fx = setup_mutual_trade(&pool, "again", MutualTradeOptions::default()).await;
    let (a, b) = (fx.user1_id, fx.user2_id);
    run_matcher(&pool).await;
    let first = assert_both_see(&pool, a, b, Some("PENDING")).await.unwrap();
    assert_eq!(json_i64(&first, "rematchCount"), 0);
    assert!(first["lastTerminalStatus"].is_null());
    let id = json_i64(&first, "id");
    let items = (fx.merch_a_id, fx.merch_b_id);

    for (round, rejecting) in [(1, a), (2, b), (3, a)] {
        assert_eq!(
            offer_one_for_one(&pool, id, a, b, items).await,
            StatusCode::OK
        );
        assert_eq!(
            post_status(&pool, id, rejecting, "REJECTED").await,
            StatusCode::OK
        );
        assert_both_see(&pool, a, b, None).await;

        assert_eq!(run_matcher(&pool).await, 1);
        for (user, partner) in [(a, b), (b, a)] {
            let seen = seen_with(&pool, user, partner).await.unwrap();
            assert_eq!(json_i64(&seen, "id"), id);
            assert_eq!(seen["status"], "PENDING");
            assert_eq!(seen["lastTerminalStatus"], "REJECTED");
            assert_eq!(json_i64(&seen, "rematchCount"), round);
            assert!(merch_ids(&seen, "selectedItems").is_empty());
        }
    }

    // It stays away once one side no longer wants the trade.
    assert_eq!(post_status(&pool, id, a, "REJECTED").await, StatusCode::OK);
    set_inventory(&pool, a, fx.merch_b_id, "WANT", 0).await;
    assert_eq!(run_matcher(&pool).await, 0);
    assert_both_see(&pool, a, b, None).await;
}

#[sqlx::test]
async fn test_banned_user_is_not_matched_until_unbanned(pool: PgPool) {
    let fx = setup_mutual_trade(&pool, "ban", MutualTradeOptions::default()).await;
    let (a, b) = (fx.user1_id, fx.user2_id);
    let admin = login_guest(&pool, "ban-admin", "tok3").await;
    grant_global_role(&pool, admin, "admin").await;

    set_banned(&pool, admin, b, true).await;
    run_matcher(&pool).await;
    assert!(seen_with(&pool, a, b).await.is_none());

    set_banned(&pool, admin, b, false).await;
    run_matcher(&pool).await;
    assert_both_see(&pool, a, b, Some("PENDING")).await;
}

// --- Random action sequences ---

struct Sim<'a> {
    pool: &'a PgPool,
    rng: Rng,
    admin: i64,
    users: Vec<i64>,
    merch: Vec<i64>,
    /// How often each kind of step took effect.
    done: BTreeMap<&'static str, u32>,
}

type MatchRow = (i32, i32, i32, i32, String, String, i32);

impl Sim<'_> {
    fn count(&mut self, what: &'static str, n: usize) {
        if n > 0 {
            *self.done.entry(what).or_default() += n as u32;
        }
    }

    async fn match_rows(&self) -> Vec<MatchRow> {
        sqlx::query_as(
            "SELECT id, user1_id, user2_id, event_id, group_name, status, rematch_count
             FROM matches ORDER BY id",
        )
        .fetch_all(self.pool)
        .await
        .unwrap()
    }

    /// One user does one thing, choosing from what their match list shows.
    async fn act(&mut self) -> String {
        let user = self.users[self.rng.below(self.users.len() as u64) as usize];
        let banned = load_world(self.pool).await.banned.contains(&(user as i32));

        if self.rng.chance(30) {
            let merch = self.merch[self.rng.below(self.merch.len() as u64) as usize];
            let status = ["WANT", "TRADE"][self.rng.below(2) as usize];
            let quantity = self.rng.below(3) as i32;
            let before = self.match_rows().await;
            set_inventory(self.pool, user, merch, status, quantity).await;
            let cancelled = self.newly(&before, "CANCELLED").await;
            self.count("cancelled", cancelled);
            return format!("user {user} sets {status} {merch} to {quantity}");
        }
        if self.rng.chance(if banned { 40 } else { 4 }) {
            set_banned(self.pool, self.admin, user, !banned).await;
            self.count(if banned { "unban" } else { "ban" }, 1);
            return format!("user {user} banned: {}", !banned);
        }

        // Skip matches this user is finished with.
        let mut listed = list_user_matches(self.pool, user).await;
        listed.retain(|m| m["status"] != "CANCELLED" && m["inventoryApplied"] != true);
        if listed.is_empty() {
            return format!("user {user} has no match to act on");
        }
        let seen = &listed[self.rng.below(listed.len() as u64) as usize];
        let id = json_i64(seen, "id");
        let partner = partner_of(seen, user);
        let status = seen["status"].as_str().unwrap();
        let proposed_by_me = json_i64(seen, "offeredBy") == user;
        let (action, result) = match status {
            "PENDING" | "OFFERED" if self.rng.chance(20) => {
                ("reject", post_status(self.pool, id, user, "REJECTED").await)
            }
            "PENDING" => {
                let (give, take) = (merch_ids(seen, "userHaves"), merch_ids(seen, "userWants"));
                assert!(
                    !give.is_empty() && !take.is_empty(),
                    "a PENDING match must offer something to trade: {seen}"
                );
                let items = (
                    give[self.rng.below(give.len() as u64) as usize],
                    take[self.rng.below(take.len() as u64) as usize],
                );
                let result = offer_one_for_one(self.pool, id, user, partner, items).await;
                assert!(
                    banned || result == StatusCode::OK,
                    "an offer built from the match list must be accepted, got {result}: {seen}"
                );
                ("offer", result)
            }
            "OFFERED" if !proposed_by_me => {
                ("accept", post_status(self.pool, id, user, "ACCEPTED").await)
            }
            "ACCEPTED" => (
                "complete",
                post_status(self.pool, id, user, "COMPLETED").await,
            ),
            "COMPLETED" if seen["completedByMe"] != true => (
                "complete",
                post_status(self.pool, id, user, "COMPLETED").await,
            ),
            "COMPLETED" => ("apply", apply_inventory(self.pool, id, user).await),
            _ => return format!("user {user} waits on {status} match {id}"),
        };
        assert!(!result.is_server_error(), "{action} returned {result}");
        if result == StatusCode::OK {
            self.count(action, 1);
        }
        format!("user {user}: {action} match {id} ({status}) -> {result}")
    }

    async fn newly(&self, before: &[MatchRow], status: &str) -> usize {
        let was = |id: i32| before.iter().any(|b| b.0 == id && b.5 == status);
        self.match_rows()
            .await
            .iter()
            .filter(|m| m.5 == status && !was(m.0))
            .count()
    }

    /// Holds at every moment, whatever users did.
    async fn check_views(&self, history: &[String]) {
        let mut lists = BTreeMap::new();
        for &user in &self.users {
            lists.insert(user, list_user_matches(self.pool, user).await);
        }
        let world = load_world(self.pool).await;
        let rows = self.match_rows().await;
        for (id, user1, user2, event, group, status, _) in &rows {
            for user in [*user1, *user2] {
                let seen = lists[&(user as i64)]
                    .iter()
                    .find(|m| json_i64(m, "id") == *id as i64)
                    .map(|m| m["status"].as_str().unwrap());
                // Rejected matches are hidden; everything else is shown to
                // both users with the same status.
                let expected = (status != "REJECTED").then_some(status.as_str());
                assert_eq!(seen, expected, "match {id} for user {user}: {history:#?}");
            }

            // A match nobody has made an offer on, new or reopened, starts empty.
            if status == "PENDING" {
                let seen = lists[&(*user1 as i64)]
                    .iter()
                    .find(|m| json_i64(m, "id") == *id as i64)
                    .unwrap();
                assert!(
                    merch_ids(seen, "selectedItems").is_empty(),
                    "match {id} kept an old offer: {history:#?}"
                );
            }

            // An open match always has something to give in both directions.
            if ["PENDING", "OFFERED", "ACCEPTED"].contains(&status.as_str()) {
                for (giver, receiver) in [(user1, user2), (user2, user1)] {
                    let holds = |user: &i32, status: &str, merch: i32| {
                        world.inventory.iter().any(|i| {
                            i.user == *user
                                && i.status == status
                                && i.quantity > 0
                                && i.merch.id == merch
                        })
                    };
                    let tradable = world.inventory.iter().any(|i| {
                        i.merch.live
                            && i.merch.event_id == *event
                            && i.merch.group.as_ref() == Some(group)
                            && holds(giver, "TRADE", i.merch.id)
                            && holds(receiver, "WANT", i.merch.id)
                    });
                    assert!(tradable, "match {id} is open but dead: {history:#?}");
                }
            }
        }
        let shown: usize = lists.values().map(Vec::len).sum();
        let visible = rows.iter().filter(|m| m.5 != "REJECTED").count();
        assert_eq!(shown, visible * 2, "no stray matches: {history:#?}");
    }

    /// A pass creates and reopens exactly what the rules say, and leaves
    /// every other match alone.
    async fn pass(&mut self, history: &[String]) {
        let mut expected = self.match_rows().await;
        let mut inserted = Vec::new();
        for (user1, user2, event, group, terminal) in expected_edges(&load_world(self.pool).await) {
            if terminal.is_none() {
                inserted.push((user1, user2, event, group));
                continue;
            }
            let row = expected
                .iter_mut()
                .find(|m| {
                    [(m.1, m.2), (m.2, m.1)].contains(&(user1, user2))
                        && (m.3, &m.4) == (event, &group)
                })
                .unwrap();
            self.count("reopened", 1);
            row.5 = "PENDING".to_string();
            row.6 += 1;
        }
        self.count("created", inserted.len());

        run_matcher(self.pool).await;
        let mut rows = self.match_rows().await;
        let new_rows = rows.split_off(expected.len());
        assert_eq!(rows, expected, "existing matches: {history:#?}");
        let mut created: Vec<_> = new_rows
            .into_iter()
            .map(|m| {
                assert_eq!((m.5.as_str(), m.6), ("PENDING", 0));
                (m.1, m.2, m.3, m.4)
            })
            .collect();
        created.sort();
        inserted.sort();
        assert_eq!(created, inserted, "new matches: {history:#?}");
        assert_eq!(run_matcher(self.pool).await, 0, "a second pass is idle");
    }
}

async fn check_random_journey(pool: &PgPool, seed: u64) {
    let admin = login_guest(pool, "journey-admin", "tok").await;
    let event = create_event(pool, "Journey", admin).await;
    grant_global_role(pool, admin, "admin").await;
    let mut merch = Vec::new();
    for group in ["G1", "G2"] {
        for n in 0..3 {
            merch.push(create_merch(pool, event, &format!("{group}-{n}"), group).await);
        }
    }
    let mut users = Vec::new();
    for n in 0..7 {
        users.push(login_guest(pool, &format!("journey-{n}"), "tok").await);
    }
    let mut sim = Sim {
        pool,
        rng: Rng(seed),
        admin,
        users,
        merch,
        done: BTreeMap::new(),
    };
    for user in sim.users.clone() {
        for merch in sim.merch.clone() {
            let status = ["WANT", "TRADE"][sim.rng.below(2) as usize];
            set_inventory(pool, user, merch, status, 2).await;
        }
    }

    let mut history = vec![format!("seed {seed}")];
    for step in 0..240 {
        if step % 4 == 0 {
            sim.pass(&history).await;
            history.push("matcher pass".to_string());
        } else {
            let action = sim.act().await;
            history.push(action);
        }
        sim.check_views(&history).await;
    }

    for what in [
        "created",
        "reopened",
        "cancelled",
        "offer",
        "accept",
        "reject",
        "complete",
        "apply",
        "ban",
        "unban",
    ] {
        assert!(
            sim.done.contains_key(what),
            "seed {seed} never saw {what}: {:?}",
            sim.done
        );
    }
}

#[sqlx::test]
async fn test_random_journey_seed_1(pool: PgPool) {
    check_random_journey(&pool, 1).await;
}

#[sqlx::test]
async fn test_random_journey_seed_2(pool: PgPool) {
    check_random_journey(&pool, 2).await;
}

#[sqlx::test]
async fn test_random_journey_seed_3(pool: PgPool) {
    check_random_journey(&pool, 3).await;
}
