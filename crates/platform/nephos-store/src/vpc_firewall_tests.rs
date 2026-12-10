//! Atomicity test for `replace_both` (issue #372): a failure midway leaves
//! nothing changed.

use super::tests::{rule, vpc};
use super::{Action, Direction, Error, get, replace, replace_both};
use crate::tests::fresh_database;

#[tokio::test]
async fn replace_both_leaves_nothing_changed_when_the_second_direction_fails() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let id = vpc(pool).await;

    // A committed original state in both directions.
    let inbound = [rule(Action::Drop)];
    let outbound = [rule(Action::Accept)];
    replace(pool, id, Direction::In, &inbound).await.unwrap();
    replace(pool, id, Direction::Out, &outbound).await.unwrap();

    // A NUL byte in the comment slips past `validate` (which only checks length
    // and newlines), but Postgres rejects U+0000 in `text`. The failure
    // therefore lands midway: inbound has already been rewritten inside the
    // transaction when the outbound insert fails.
    let mut bad = rule(Action::Reject);
    bad.comment = Some("bad\0comment".into());
    let new_inbound = [rule(Action::Accept)];

    let mut tx = pool.begin().await.unwrap();
    let result = replace_both(&mut tx, id, &new_inbound, &[bad]).await;
    assert!(
        matches!(result, Err(Error::Sql(_))),
        "the NUL comment must fail at the database, not in validate"
    );
    tx.rollback().await.unwrap();

    // The rollback restored the original rules: nothing changed.
    let stored = get(pool, id).await.unwrap();
    assert_eq!(stored.inbound, inbound);
    assert_eq!(stored.outbound, outbound);
}
