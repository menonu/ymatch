//! Periodic matcher: candidate scan, PENDING insert, and ADR 0012 rematch reopen.
//!
//! [`MatchRepository::list_match_candidates`] finds every pair to act on in
//! one query; `matching.rs` then calls `insert_pending` or `reopen_terminal`
//! for each.

use super::{MatchCandidate, MatchRepository};
use crate::error::AppError;
use sqlx::Row;

impl MatchRepository {
    /// Pairs with a mutual TRADE/WANT edge in one group that need a match
    /// inserted or reopened, oldest seeding WANT first.
    ///
    /// One query however many WANTs and partners there are (#607). Its cost
    /// still grows with the WANT × TRADE pairs per item:
    ///
    /// 1. `usable` — WANT/TRADE rows that may take part: quantity > 0
    ///    (ADR 0010 / 0012), merch live and trade-enabled, non-empty group
    ///    (ADR 0001), user not banned. `is_free` is false while the user has
    ///    that merch in an OFFERED/ACCEPTED match.
    /// 2. `pairs` — every "one TRADEs what the other WANTs" row, aggregated
    ///    per unordered pair (`lo` < `hi`) and group. Both directions must
    ///    exist. `lo_since` / `hi_since` is the oldest WANT of that user
    ///    that may *seed* a match, i.e. a free WANT meeting a free TRADE;
    ///    items that are not free can still reciprocate.
    /// 3. The user with the oldest seeding WANT becomes `user1`. Pairs whose
    ///    match is active or COMPLETED are dropped (ADR 0012).
    ///
    /// `group_key` stands in for `(event_id, group_name)` to keep the rows
    /// being aggregated small.
    pub async fn list_match_candidates(&self) -> Result<Vec<MatchCandidate>, AppError> {
        let mut tx = self.pool.begin().await?;
        // For this transaction only. JIT-compiling the query costs more than
        // running it. Nested loops get picked when the planner underestimates
        // `usable`, and then compare every WANT with every TRADE; this is
        // always a whole-table job, so hash joins are the right shape.
        sqlx::query(
            "SELECT set_config('jit', 'off', true), set_config('enable_nestloop', 'off', true)",
        )
        .execute(&mut *tx)
        .await?;
        let rows = sqlx::query(
            r#"
            WITH merch AS (
                SELECT id, MIN(id) OVER (PARTITION BY event_id, group_name) AS group_key
                FROM merchandise
                WHERE is_deleted = false AND trade_enabled = true AND group_name <> ''
            ),
            locked AS (
                SELECT DISTINCT p.user_id, mi.merch_id
                FROM matches mat
                JOIN match_items mi ON mi.match_id = mat.id
                CROSS JOIN LATERAL (VALUES (mat.user1_id), (mat.user2_id)) AS p(user_id)
                WHERE mat.status IN ('OFFERED', 'ACCEPTED')
            ),
            usable AS MATERIALIZED (
                SELECT i.user_id, i.merch_id, i.status, m.group_key,
                       COALESCE(i.updated_at, 'infinity') AS since,
                       l.user_id IS NULL AS is_free
                FROM inventory i
                JOIN merch m ON m.id = i.merch_id
                JOIN users u ON u.id = i.user_id
                LEFT JOIN locked l ON l.user_id = i.user_id AND l.merch_id = i.merch_id
                WHERE i.status IN ('WANT', 'TRADE')
                  AND i.quantity > 0
                  AND u.is_banned = false
            ),
            pairs AS (
                SELECT LEAST(w.user_id, t.user_id) AS lo,
                       GREATEST(w.user_id, t.user_id) AS hi,
                       w.group_key,
                       MIN(w.since) FILTER (
                           WHERE w.user_id < t.user_id AND w.is_free AND t.is_free) AS lo_since,
                       MIN(w.since) FILTER (
                           WHERE w.user_id > t.user_id AND w.is_free AND t.is_free) AS hi_since
                FROM usable w
                JOIN usable t ON t.merch_id = w.merch_id AND t.user_id <> w.user_id
                WHERE w.status = 'WANT' AND t.status = 'TRADE'
                GROUP BY 1, 2, 3
                HAVING bool_or(w.user_id < t.user_id) AND bool_or(w.user_id > t.user_id)
            )
            SELECT CASE WHEN d.lo_seeds THEN p.lo ELSE p.hi END AS want_user_id,
                   CASE WHEN d.lo_seeds THEN p.hi ELSE p.lo END AS trade_user_id,
                   g.event_id, g.group_name,
                   mat.id AS match_id, mat.status AS match_status
            FROM pairs p
            CROSS JOIN LATERAL (
                SELECT p.lo_since IS NOT NULL
                       AND (p.hi_since IS NULL OR p.lo_since <= p.hi_since) AS lo_seeds
            ) d
            JOIN merchandise g ON g.id = p.group_key
            LEFT JOIN matches mat
                   ON LEAST(mat.user1_id, mat.user2_id) = p.lo
                  AND GREATEST(mat.user1_id, mat.user2_id) = p.hi
                  AND mat.event_id = g.event_id
                  AND mat.group_name = g.group_name
            WHERE (p.lo_since IS NOT NULL OR p.hi_since IS NOT NULL)
              -- Keep in step with `matching::existing_match_action`.
              AND (mat.id IS NULL OR mat.status IN ('REJECTED', 'CANCELLED'))
            ORDER BY LEAST(p.lo_since, p.hi_since), want_user_id, trade_user_id
            "#,
        )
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
              AND status IN ('REJECTED', 'CANCELLED')
            RETURNING id, user1_id
            "#,
        )
        .bind(match_id)
        .bind(prior_status)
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
