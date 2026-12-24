//! Periodic matcher: set-based candidate scan (#607).
//!
//! The scan is checked against [`expected_edges`], a brute-force restatement
//! of the matching rules, on pseudo-random inventories that mix every filter.
//!
//! [`journey`] checks what users see while they act on their matches through
//! the API, with matcher passes in between.

mod journey;

use crate::common::*;
use backend::matching::run_matching_algorithm;
use backend::repositories::match_::MatchRepository;
use sqlx::postgres::PgPoolOptions;
use std::collections::BTreeMap;
use std::time::Duration;

/// Small deterministic generator, so a failing seed can be replayed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone)]
struct Merch {
    id: i32,
    event_id: i32,
    group: Option<String>,
    live: bool,
}

struct Inv {
    user: i32,
    merch: Merch,
    status: String,
    quantity: i32,
    /// Distinct per row, so "earliest WANT" is unambiguous.
    age: i32,
}

#[derive(Default)]
struct World {
    banned: Vec<i32>,
    inventory: Vec<Inv>,
    /// `(user1, user2, event, group, status)`
    matches: Vec<(i32, i32, i32, String, String)>,
    /// `(user, merch)` in an OFFERED/ACCEPTED match.
    locked: Vec<(i32, i32)>,
}

async fn insert_user(pool: &PgPool, name: &str, banned: bool) -> i32 {
    sqlx::query_scalar("INSERT INTO users (username, is_banned) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(banned)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn insert_event(pool: &PgPool, name: &str) -> i32 {
    sqlx::query_scalar("INSERT INTO events (name) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn insert_inventory(pool: &PgPool, row: &Inv) {
    sqlx::query(
        "INSERT INTO inventory (user_id, merch_id, status, quantity, updated_at)
         VALUES ($1, $2, $3, $4, TIMESTAMPTZ '2026-01-01' + make_interval(secs => $5))",
    )
    .bind(row.user)
    .bind(row.merch.id)
    .bind(&row.status)
    .bind(row.quantity)
    .bind(row.age as f64)
    .execute(pool)
    .await
    .unwrap();
}

async fn random_world(pool: &PgPool, rng: &mut Rng) -> World {
    let mut world = World::default();
    let mut users = Vec::new();
    for n in 0..9 {
        let banned = rng.chance(12);
        let id = insert_user(pool, &format!("matcher-{n}"), banned).await;
        users.push(id);
        if banned {
            world.banned.push(id);
        }
    }

    let mut merch = Vec::new();
    for e in 0..2 {
        let event_id = insert_event(pool, &format!("Event {e}")).await;
        // The same group names exist in both events; NULL and '' never match.
        for group in [Some("G1"), Some("G2"), Some(""), None] {
            for m in 0..4 {
                let (deleted, enabled) = (rng.chance(10), !rng.chance(10));
                let id = sqlx::query_scalar(
                    "INSERT INTO merchandise (event_id, name, group_name, is_deleted, trade_enabled)
                     VALUES ($1, $2, $3, $4, $5) RETURNING id",
                )
                .bind(event_id)
                .bind(format!("m{m}"))
                .bind(group)
                .bind(deleted)
                .bind(enabled)
                .fetch_one(pool)
                .await
                .unwrap();
                merch.push(Merch {
                    id,
                    event_id,
                    group: group.map(str::to_string),
                    live: !deleted && enabled,
                });
            }
        }
    }

    // Shuffled ages: insertion order must not decide who comes first.
    let mut ages: Vec<i32> = (0..(users.len() * merch.len() * 3) as i32).collect();
    for i in (1..ages.len()).rev() {
        ages.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for &user in &users {
        for m in &merch {
            for (status, percent) in [("WANT", 40), ("TRADE", 40), ("HAVE", 10)] {
                let age = ages.pop().unwrap();
                if rng.chance(percent) {
                    let row = Inv {
                        user,
                        merch: m.clone(),
                        status: status.to_string(),
                        quantity: if rng.chance(12) { 0 } else { 1 },
                        age,
                    };
                    insert_inventory(pool, &row).await;
                    world.inventory.push(row);
                }
            }
        }
    }

    let groups: BTreeMap<(i32, String), Vec<i32>> =
        merch.iter().fold(BTreeMap::new(), |mut acc, m| {
            if let Some(g) = m.group.as_ref().filter(|g| !g.is_empty()) {
                acc.entry((m.event_id, g.clone())).or_default().push(m.id);
            }
            acc
        });
    for ((event_id, group), merch_ids) in &groups {
        for (i, &a) in users.iter().enumerate() {
            for &b in &users[i + 1..] {
                if !rng.chance(30) {
                    continue;
                }
                let (u1, u2) = if rng.chance(50) { (a, b) } else { (b, a) };
                let status = [
                    "PENDING",
                    "OFFERED",
                    "ACCEPTED",
                    "COMPLETED",
                    "REJECTED",
                    "CANCELLED",
                ][rng.below(6) as usize];
                let match_id: i32 = sqlx::query_scalar(
                    "INSERT INTO matches (user1_id, user2_id, status, event_id, group_name)
                     VALUES ($1, $2, $3, $4, $5) RETURNING id",
                )
                .bind(u1)
                .bind(u2)
                .bind(status)
                .bind(event_id)
                .bind(group)
                .fetch_one(pool)
                .await
                .unwrap();
                let leg = merch_ids[rng.below(merch_ids.len() as u64) as usize];
                sqlx::query(
                    "INSERT INTO match_items (match_id, giver_user_id, merch_id, quantity)
                     VALUES ($1, $2, $3, 1)",
                )
                .bind(match_id)
                .bind(u1)
                .bind(leg)
                .execute(pool)
                .await
                .unwrap();
                if matches!(status, "OFFERED" | "ACCEPTED") {
                    world.locked.extend([(u1, leg), (u2, leg)]);
                }
                world
                    .matches
                    .push((u1, u2, *event_id, group.clone(), status.to_string()));
            }
        }
    }
    world
}

/// The matching rules, spelled out: walk WANTs oldest first; a TRADE partner
/// who also WANTs something the wanter TRADEs in the same group is an edge.
/// The first edge found for a pair and group decides who becomes `user1`.
///
/// Returns `(user1, user2, event, group, terminal status to reopen)`.
fn expected_edges(world: &World) -> Vec<(i32, i32, i32, String, Option<String>)> {
    let usable = |i: &Inv, status: &str| {
        i.status == status
            && i.quantity > 0
            && i.merch.live
            && i.merch.group.as_deref().is_some_and(|g| !g.is_empty())
    };
    // Banned users and locked items only disqualify the seeding direction.
    let free =
        |i: &Inv| !world.banned.contains(&i.user) && !world.locked.contains(&(i.user, i.merch.id));

    let mut wants: Vec<&Inv> = world
        .inventory
        .iter()
        .filter(|i| usable(i, "WANT") && free(i))
        .collect();
    wants.sort_by_key(|i| i.age);

    let mut edges: Vec<(i32, i32, i32, String, Option<String>)> = Vec::new();
    for want in wants {
        let (event, group) = (want.merch.event_id, want.merch.group.clone().unwrap());
        for trade in world.inventory.iter().filter(|t| {
            usable(t, "TRADE") && free(t) && t.merch.id == want.merch.id && t.user != want.user
        }) {
            let (a, b) = (want.user, trade.user);
            let reciprocal = world.inventory.iter().any(|y| {
                usable(y, "TRADE")
                    && y.user == a
                    && y.merch.event_id == event
                    && y.merch.group.as_deref() == Some(&group)
                    && world
                        .inventory
                        .iter()
                        .any(|z| usable(z, "WANT") && z.user == b && z.merch.id == y.merch.id)
            });
            let same_pair = |u1: i32, u2: i32| (u1, u2) == (a, b) || (u2, u1) == (a, b);
            if !reciprocal
                || edges
                    .iter()
                    .any(|e| same_pair(e.0, e.1) && e.2 == event && e.3 == group)
            {
                continue;
            }
            let existing = world
                .matches
                .iter()
                .find(|m| same_pair(m.0, m.1) && m.2 == event && m.3 == group)
                .map(|m| m.4.as_str());
            if matches!(existing, None | Some("REJECTED") | Some("CANCELLED")) {
                edges.push((a, b, event, group.clone(), existing.map(str::to_string)));
            }
        }
    }
    edges
}

/// `(user1, user2, event, group, status, rematch_count)`
async fn match_rows(pool: &PgPool) -> Vec<(i32, i32, i32, String, String, i32)> {
    sqlx::query_as(
        "SELECT user1_id, user2_id, event_id, group_name, status, rematch_count FROM matches",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn match_ids(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar("SELECT id FROM matches ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn check_random_world(pool: &PgPool, seed: u64) {
    let world = random_world(pool, &mut Rng(seed)).await;

    let actual: Vec<_> = MatchRepository::new(pool.clone())
        .list_match_candidates(Duration::from_secs(30))
        .await
        .unwrap()
        .into_iter()
        .map(|c| {
            (
                c.want_user_id,
                c.trade_user_id,
                c.event_id,
                c.group_name,
                c.terminal_match.map(|(_, status)| status),
            )
        })
        .collect();
    let mut expected = expected_edges(&world);

    // Seed order: a candidate's position follows the WANT that produced it.
    // Partners of one WANT have no defined order, so compare the wanters.
    let wanters = |edges: &[(i32, i32, i32, String, Option<String>)]| -> Vec<i32> {
        edges.iter().map(|e| e.0).collect()
    };
    assert_eq!(wanters(&actual), wanters(&expected), "order, seed {seed}");
    let mut sorted = actual.clone();
    sorted.sort();
    expected.sort();
    assert_eq!(sorted, expected, "edges, seed {seed}");
    assert!(
        expected.iter().any(|e| e.4.is_none()) && expected.iter().any(|e| e.4.is_some()),
        "seed {seed} must cover both insert and reopen"
    );

    // A pass inserts or reopens exactly the expected matches, and leaves
    // nothing for the next one.
    let mut rows_expected = match_rows(pool).await;
    for (user1, user2, event, group, terminal) in &expected {
        if terminal.is_some() {
            // Reopened in place: same row, same user order.
            let row = rows_expected
                .iter_mut()
                .find(|m| {
                    ((m.0, m.1) == (*user1, *user2) || (m.1, m.0) == (*user1, *user2))
                        && (m.2, &m.3) == (*event, group)
                })
                .unwrap();
            row.4 = "PENDING".to_string();
            row.5 += 1;
        } else {
            rows_expected.push((
                *user1,
                *user2,
                *event,
                group.clone(),
                "PENDING".to_string(),
                0,
            ));
        }
    }
    rows_expected.sort();
    let ids_before = match_ids(pool).await;
    let created = run_matching_algorithm(pool).await.unwrap();
    assert_eq!(created as usize, expected.len(), "seed {seed}");
    let mut rows = match_rows(pool).await;
    rows.sort();
    assert_eq!(rows, rows_expected, "persisted matches, seed {seed}");
    let ids_after = match_ids(pool).await;
    assert_eq!(
        ids_after[..ids_before.len()],
        ids_before,
        "existing matches keep their ids, seed {seed}"
    );
    assert_eq!(run_matching_algorithm(pool).await.unwrap(), 0);
}

#[sqlx::test]
async fn test_candidates_match_the_rules_seed_1(pool: PgPool) {
    check_random_world(&pool, 1).await;
}

#[sqlx::test]
async fn test_candidates_match_the_rules_seed_2(pool: PgPool) {
    check_random_world(&pool, 2).await;
}

#[sqlx::test]
async fn test_candidates_match_the_rules_seed_5(pool: PgPool) {
    check_random_world(&pool, 5).await;
}

#[sqlx::test]
async fn test_candidates_match_the_rules_seed_4(pool: PgPool) {
    check_random_world(&pool, 4).await;
}

#[sqlx::test]
async fn test_slow_candidate_query_is_cancelled(pool: PgPool) {
    // One connection, so the next pass reuses the one with the cancelled query.
    let matcher_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();

    // Holding this lock makes the query wait until it is cancelled.
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE inventory IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let scan = MatchRepository::new(matcher_pool.clone());
    let blocked = tokio::time::timeout(
        Duration::from_secs(10),
        scan.list_match_candidates(Duration::from_millis(100)),
    )
    .await
    .expect("PostgreSQL cancels the query");
    let error = blocked.err().expect("a cancelled query is an error");
    assert!(error.to_string().contains("statement timeout"), "{error}");
    blocker.rollback().await.unwrap();

    run_matching_algorithm(&matcher_pool)
        .await
        .expect("the next pass runs normally");
    let limit: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&matcher_pool)
        .await
        .unwrap();
    assert_eq!(limit, "0", "the limit does not leak to other queries");
}
