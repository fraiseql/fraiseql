use super::*;

async fn exists(db: &FreshDatabase, name: &str) -> bool {
    let admin = PgPoolOptions::new().max_connections(1).connect(db.service.url()).await.unwrap();
    let found = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name)
        .fetch_one(&admin)
        .await
        .unwrap();
    admin.close().await;
    found
}

/// A test that panics, or returns, before awaiting [`FreshDatabase::drop`] still loses
/// its database: the next run reads no leftover from it.
///
/// The database is made on the witness's server, which the witness keeps up: with no
/// `DATABASE_URL` each [`fresh_database`] spawns a server of its own, which would go with
/// the database and leave nothing to look on.
#[tokio::test]
async fn a_database_left_undropped_is_dropped_on_the_way_out() {
    let Some(witness) = fresh_database("witness").await else {
        return;
    };
    let db = database_on(Service::from_url(witness.service.url().to_owned()), "unwound").await;
    let name = db.name.clone();
    let _held = db.pool().await;
    let by_url = PgPoolOptions::new().max_connections(1).connect(&db.url()).await.unwrap();
    let reached: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&by_url)
        .await
        .unwrap();
    by_url.close().await;
    assert_eq!(reached, name, "the URL names another database");
    assert!(exists(&witness, &name).await, "{name} was never created");
    std::mem::drop(db);
    let gone = !exists(&witness, &name).await;
    witness.drop().await;
    assert!(gone, "{name} outlived the value that owned it");
}

/// The name fits PostgreSQL's 63 bytes whatever the tag's length and whatever the
/// process, counter and clock add to it: a long tag cannot pass on a short draw and fail on
/// a long one.
#[test]
fn a_database_name_fits_at_every_draw() {
    let long = "a_tag_long_enough_to_crowd_out_the_numbers_after_it";
    for tag in ["t", "login_reset_first", long] {
        let name = database_name(tag, u32::MAX, u32::MAX, 999_999_999);
        assert!(name.len() < 64, "{name} is {} bytes", name.len());
        assert!(name.ends_with(&format!("_{}_{}_999999999", u32::MAX, u32::MAX)), "{name}");
    }
    assert_eq!(database_name("t", 7, 0, 5), "fq_boot_t_7_0_5", "a short tag is kept whole");
}

/// A tag outside lowercase ASCII is still refused.
#[test]
#[should_panic(expected = "lowercase ASCII")]
fn a_database_tag_outside_lowercase_ascii_is_refused() {
    database_name("Login-Reset", 1, 0, 0);
}
