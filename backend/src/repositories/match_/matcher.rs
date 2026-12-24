//! Periodic matcher: candidate scan, PENDING insert, and ADR 0012 rematch reopen.
//!
//! [`MatchRepository::list_match_candidates`] finds every pair to act on in
//! one query; `matching.rs` then calls `insert_pending` or `reopen_terminal`
//! for each.

use super::{MatchCandidate, MatchRepository, REMATCHABLE_STATUSES};
use crate::error::AppError;
use sqlx::Row;
use std::time::Duration;

impl MatchRepository {
    /// Pairs with a mutual TRADE/WANT edge in one group that need a match
    /// inserted or reopened, oldest seeding WANT first.
    ///
    /// One query however many WANTs and partners there are (#607). Its cost
    /// still grows with the WANT × TRADE pairs per item.
    ///
    /// Each step holds one kind of rule:
    ///
    /// | To change | Edit |
    /// |---|---|
    /// | which merch can be matched | `matchable_merch` |
    /// | what a match group is (ADR 0001) | `PARTITION BY` in `matchable_merch`, and the final join to `matches` |
    /// | which matches lock an item | `locked` |
    /// | what a locked item may not do | `CASE` in `edges` |
    /// | which users / inventory rows take part | `usable` |
    /// | what counts as supply for a WANT | `edges`, and the status list in `usable` |
    /// | what makes a pair mutual | `pairs` (`HAVING`) |
    /// | which existing matches are reopened | [`REMATCHABLE_STATUSES`] |
    /// | who becomes `user1` | `directed` |
    /// | processing order | final `ORDER BY` |
    ///
    /// `tests/matcher` restates the rules as plain loops (`expected_edges`);
    /// change it together with the query.
    ///
    /// PostgreSQL cancels the query after `timeout`, which also covers waiting
    /// for locks.
    pub async fn list_match_candidates(
        &self,
        timeout: Duration,
    ) -> Result<Vec<MatchCandidate>, AppError> {
        let mut tx = self.pool.begin().await?;
        // For this transaction only. JIT-compiling the query costs more than
        // running it. Nested loops get picked when the planner underestimates
        // `usable`, and then compare every WANT with every TRADE; this is
        // always a whole-table job, so hash joins are the right shape.
        sqlx::query(
            "SELECT set_config('jit', 'off', true), set_config('enable_nestloop', 'off', true),
                    set_config('statement_timeout', $1, true)",
        )
        .bind(format!("{}ms", timeout.as_millis()))
        .execute(&mut *tx)
        .await?;
        let rows = sqlx::query(
            r#"
            WITH matchable_merch AS (
                -- `group_key` is one integer per (event, group).
                SELECT id, MIN(id) OVER (PARTITION BY event_id, group_name) AS group_key
                FROM merchandise
                WHERE is_deleted = false
                  AND trade_enabled = true
                  AND group_name <> ''                      -- also drops NULL (ADR 0001)
            ),
            locked AS (
                -- Items a user has on the table in an ongoing negotiation.
                SELECT DISTINCT participant.user_id, mi.merch_id
                FROM matches mat
                JOIN match_items mi ON mi.match_id = mat.id
                CROSS JOIN LATERAL (VALUES (mat.user1_id), (mat.user2_id))
                    AS participant(user_id)
                WHERE mat.status IN ('OFFERED', 'ACCEPTED')
            ),
            usable AS MATERIALIZED (
                SELECT i.user_id, i.merch_id, i.status, m.group_key,
                       COALESCE(i.updated_at, 'infinity') AS since,
                       locked.user_id IS NOT NULL AS is_locked
                FROM inventory i
                JOIN matchable_merch m ON m.id = i.merch_id
                JOIN users u ON u.id = i.user_id
                LEFT JOIN locked ON locked.user_id = i.user_id
                                AND locked.merch_id = i.merch_id
                WHERE i.status IN ('WANT', 'TRADE')
                  AND i.quantity > 0                        -- ADR 0010 / 0012
                  AND u.is_banned = false
            ),
            edges AS (
                -- `trader` TRADEs something `wanter` WANTs.
                -- An edge with a locked item can complete a pair but not start
                -- one, so it has no `seed_since`.
                SELECT w.user_id AS wanter, t.user_id AS trader, w.group_key,
                       CASE WHEN NOT w.is_locked AND NOT t.is_locked
                            THEN w.since END AS seed_since
                FROM usable w
                JOIN usable t ON t.merch_id = w.merch_id AND t.user_id <> w.user_id
                WHERE w.status = 'WANT' AND t.status = 'TRADE'
            ),
            pairs AS (
                -- One row per two users (a < b) and group, with edges both ways.
                SELECT LEAST(wanter, trader) AS user_a,
                       GREATEST(wanter, trader) AS user_b,
                       group_key,
                       MIN(seed_since) FILTER (WHERE wanter < trader) AS a_seed_since,
                       MIN(seed_since) FILTER (WHERE wanter > trader) AS b_seed_since
                FROM edges
                GROUP BY 1, 2, 3
                HAVING bool_or(wanter < trader) AND bool_or(wanter > trader)
            ),
            directed AS (
                -- The user with the older seeding WANT is the wanter.
                SELECT *, COALESCE(a_seed_since <= b_seed_since, b_seed_since IS NULL)
                          AS a_is_wanter
                FROM pairs
                WHERE a_seed_since IS NOT NULL OR b_seed_since IS NOT NULL
            )
            SELECT CASE WHEN p.a_is_wanter THEN p.user_a ELSE p.user_b END AS want_user_id,
                   CASE WHEN p.a_is_wanter THEN p.user_b ELSE p.user_a END AS trade_user_id,
                   g.event_id, g.group_name,
                   mat.id AS match_id, mat.status AS match_status
            FROM directed p
            JOIN merchandise g ON g.id = p.group_key
            LEFT JOIN matches mat
                   ON LEAST(mat.user1_id, mat.user2_id) = p.user_a
                  AND GREATEST(mat.user1_id, mat.user2_id) = p.user_b
                  AND mat.event_id = g.event_id
                  AND mat.group_name = g.group_name
            WHERE mat.id IS NULL OR mat.status = ANY($1)
            ORDER BY LEAST(p.a_seed_since, p.b_seed_since), want_user_id, trade_user_id
            "#,
        )
        .bind(&REMATCHABLE_STATUSES[..])
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;

        Ok(rows
            .iter()
            .map(|r| MatchCandidate {
                want_user_id: r.get("want_user_id"),
                trade_user_id: r.get("trade_user_id"),
                event_id: r.get("event_id"),
                group_name: r.get("group_name"),
                terminal_match: r
                    .get::<Option<i32>, _>("match_id")
                    .map(|id| (id, r.get("match_status"))),
            })
            .collect())
    }

    /// Insert a new PENDING match for a rediscovered mutual edge.
    ///
    /// `user1_id` / `user2_id` are stored as given (matcher uses WANT user as
    /// user1 and TRADE partner as user2).
    pub async fn insert_pending(
        &self,
        user1_id: i32,
        user2_id: i32,
        event_id: i32,
        group_name: &str,
    ) -> Result<(), AppError> {
        sqlx::query(
            "INSERT INTO matches (user1_id, user2_id, status, event_id, group_name, created_at)
             VALUES ($1, $2, 'PENDING', $3, $4, NOW())",
        )
        .bind(user1_id)
        .bind(user2_id)
        .bind(event_id)
        .bind(group_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// ADR 0012 rematch: reopen REJECTED/CANCELLED → PENDING.
    ///
    /// One transaction: status + rematch annotation, clear legs, SYSTEM
    /// message with `reason`. Returns `true` if the row was still terminal
    /// and was reopened.
    pub async fn reopen_terminal(
        &self,
        match_id: i32,
        prior_status: &str,
        reason: &str,
    ) -> Result<bool, AppError> {
        let mut tx = self.pool.begin().await?;

        let updated = sqlx::query(
            r#"
            UPDATE matches
            SET status = 'PENDING',
                offered_by = NULL,
                rematch_count = rematch_count + 1,
                last_terminal_status = $2,
                last_terminal_at = NOW()
            WHERE id = $1
              AND status = ANY($3)
            RETURNING id, user1_id
            "#,
        )
        .bind(match_id)
        .bind(prior_status)
        .bind(&REMATCHABLE_STATUSES[..])
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = updated else {
            tx.rollback().await?;
            return Ok(false);
        };

        let user1_id: i32 = row.get("user1_id");
        self.delete_match_items(&mut *tx, match_id).await?;

        sqlx::query(
            r#"
            INSERT INTO messages (match_id, sender_id, content, message_type)
            VALUES ($1, $2, $3, 'SYSTEM')
            "#,
        )
        .bind(match_id)
        .bind(user1_id)
        .bind(reason)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(true)
    }
}
