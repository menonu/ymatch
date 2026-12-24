# ADR 0020: No Push When a Rejected Match Is Reopened

- **Status**: Accepted
- **Date**: 2026-12-24
- **Supersedes**: Partial supersession of [ADR 0015](0015-web-push-vapid-auto-match.md) (decision 4, only which rematches send a push; everything else in ADR 0015 is unchanged)
- **Related**: [ADR 0012](0012-rematch-after-reject-or-cancel.md) (rematch rules, unchanged). Originating issue: [#609](https://github.com/menonu/ymatch/issues/609).

## Context

ADR 0015 sends a Web Push to both users after a match is created **or reopened**. ADR 0012 reopens a `REJECTED` match on the next matcher pass while both inventories still fit, with no cooldown.

Together, these rules announce a "new match" to both users up to one matching interval after one of them rejected it, and again after every further rejection. Neither user learns anything new: nothing changed since the rejection.

A `CANCELLED` match is different. The system cancels a match when the trade becomes impossible, for example when inventory runs out, and reopens it when the trade is possible again. That is news to both users.

## Decision

The matcher's push depends on what the match was before the pass:

| Before the pass | Push to both users |
|-----------------|--------------------|
| No match | Yes |
| `CANCELLED` | Yes |
| `REJECTED` | **No** |

Only the status that the match is reopened from counts. An earlier rejection does not silence a later reopening from `CANCELLED`.

Reopening itself does not change: the match returns to both lists as `PENDING` with the "rejected before" annotation and the SYSTEM message (ADR 0012).

## Consequences

**Positive:**

- Rejecting a match no longer causes a push about the same match.
- A push from the matcher always means that a trade has become possible.

**Negative / costs:**

- If inventory changes after a rejection and makes the match more attractive, the users are not told. They see it the next time they open the Trades tab.

## Alternatives Considered

- **Keep notifying on every reopening.** Rejected: it repeats an alert that the user has just dismissed.
- **Never notify on a reopening.** Rejected: users would miss that a cancelled trade is possible again.
- **Notify only the user who did not reject.** Rejected: nothing changed for that user either, and the alert would invite an offer to someone who has just declined.
- **Do not reopen rejected matches, or add a cooldown.** Rejected: reappearing in the list is intended (ADR 0012); only the push is unwanted.
