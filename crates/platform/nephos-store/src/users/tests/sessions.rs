//! Unit tests for sessions and the last-admin guard.

use super::*;

#[tokio::test]
async fn the_last_admin_cannot_be_disabled_or_demoted() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let admin = create(db.pool(), None, &new_user("admin", true))
        .await
        .expect("admin");

    let mut change = UserChange {
        first_name: admin.first_name.clone(),
        last_name: admin.last_name.clone(),
        email: None,
        is_admin: false,
        disabled: false,
    };
    assert!(matches!(
        update(db.pool(), admin.id, &change).await,
        Err(Error::LastAdmin)
    ));
    change.is_admin = true;
    change.disabled = true;
    assert!(matches!(
        update(db.pool(), admin.id, &change).await,
        Err(Error::LastAdmin)
    ));

    // With a second admin the same change goes through.
    let second = create(db.pool(), None, &new_user("admin2", true))
        .await
        .expect("admin2");
    change.is_admin = false;
    assert!(
        !update(db.pool(), admin.id, &change)
            .await
            .expect("demote")
            .is_admin
    );
    assert!(get(db.pool(), second.id).await.expect("second").is_admin);

    // The new last admin is protected again, from both changes.
    let mut other = UserChange {
        first_name: "A".to_owned(),
        last_name: "B".to_owned(),
        email: None,
        is_admin: false,
        disabled: false,
    };
    assert!(matches!(
        update(db.pool(), second.id, &other).await,
        Err(Error::LastAdmin)
    ));
    other.is_admin = true;
    other.disabled = true;
    assert!(matches!(
        update(db.pool(), second.id, &other).await,
        Err(Error::LastAdmin)
    ));

    // With a third admin, disabling the second one is fine.
    create(db.pool(), None, &new_user("admin3", true))
        .await
        .expect("admin3");
    assert!(
        update(db.pool(), second.id, &other)
            .await
            .expect("disable")
            .disabled
    );
}

#[tokio::test]
async fn disabling_a_user_deletes_their_sessions() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("user");
    let token = token(1);
    create_session(
        db.pool(),
        &NewSession {
            token_hash: &token,
            user_id: user.id,
            source_ip: Some("10.10.40.5".parse().expect("ip")),
            user_agent: Some("test"),
            expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        },
        "password",
        None,
    )
    .await
    .expect("session");
    assert!(
        session_user(db.pool(), &token)
            .await
            .expect("lookup")
            .is_some()
    );

    let change = UserChange {
        first_name: user.first_name.clone(),
        last_name: user.last_name.clone(),
        email: None,
        is_admin: false,
        disabled: true,
    };
    update(db.pool(), user.id, &change).await.expect("disable");
    assert!(
        session_user(db.pool(), &token)
            .await
            .expect("lookup")
            .is_none(),
        "a disabled user's session is refused even if a row survived"
    );
    let remaining: i64 = sqlx::query_scalar("select count(*) from sessions")
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(remaining, 0, "the session rows are deleted too");
}

#[tokio::test]
async fn sessions_expire_and_are_swept() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("user");
    let live = token(1);
    let expired = token(2);
    create_session(
        db.pool(),
        &NewSession {
            token_hash: &live,
            user_id: user.id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        },
        "password",
        None,
    )
    .await
    .expect("live session");
    // A session that expired before it was written cannot go through
    // `create_session` (the row checks `expires_at > created_at`), which is
    // exactly the guarantee we want; write the stale row directly.
    sqlx::query(
        "insert into sessions (token_hash, user_id, method, created_at, expires_at)              values ($1, $2, 'password', now() - interval '2 hours', now() - interval '1 hour')",
    )
    .bind(&expired)
    .bind(user.id)
    .execute(db.pool())
    .await
    .expect("stale session");
    assert!(
        session_user(db.pool(), &live)
            .await
            .expect("live")
            .is_some()
    );
    assert!(
        session_user(db.pool(), &expired)
            .await
            .expect("expired")
            .is_none()
    );

    assert_eq!(delete_expired_sessions(db.pool()).await.expect("sweep"), 1);
    assert!(
        session_user(db.pool(), &expired)
            .await
            .expect("gone")
            .is_none()
    );
    assert!(
        session_user(db.pool(), &live)
            .await
            .expect("kept")
            .is_some()
    );
}

#[tokio::test]
async fn a_token_hash_must_be_32_bytes() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("user");
    let error = create_session(
        db.pool(),
        &NewSession {
            token_hash: &[1, 2, 3],
            user_id: user.id,
            source_ip: None,
            user_agent: None,
            expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        },
        "password",
        None,
    )
    .await
    .expect_err("short hash");
    assert!(matches!(error, Error::TokenHashLength(3)), "{error}");
}

#[tokio::test]
async fn deleting_sessions_can_keep_the_current_one() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("user");
    let keep = token(1);
    let other = token(2);
    for hash in [&keep, &other] {
        create_session(
            db.pool(),
            &NewSession {
                token_hash: hash,
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("session");
    }
    assert_eq!(
        delete_sessions(db.pool(), user.id, Some(&keep))
            .await
            .expect("delete"),
        1
    );
    assert!(
        session_user(db.pool(), &keep)
            .await
            .expect("kept")
            .is_some()
    );
    assert!(
        session_user(db.pool(), &other)
            .await
            .expect("gone")
            .is_none()
    );
    delete_session(db.pool(), &keep).await.expect("delete one");
    assert!(
        session_user(db.pool(), &keep)
            .await
            .expect("gone")
            .is_none()
    );
}
