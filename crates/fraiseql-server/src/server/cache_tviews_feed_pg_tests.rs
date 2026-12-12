//! #1589: a server hears `pg_tviews`' change feed, so a write it did not run evicts what it
//! made stale, and a composed list is evicted by the collections its rows belong to.
//!
//! `tv_p1589` (posts) and `tv_c1589` (comments, `fk_p1589 REFERENCES tb_p1589`) are TVIEWs
//! of a database publishing rows (`pg_tviews.publish_changes = 'rows'`). Every write here
//! goes to a base table behind the server's back, as another application would: only the
//! feed can tell the server about it.
//!
//! Every test first proves its read is served from the cache: it writes a base table in a
//! transaction that publishes nothing ([`Running::write_behind`]) and reads the old value
//! again. Only then does it write a base table and wait for the new value, so a test cannot
//! pass because nothing was cached.
//!
//! Publishing is a per-database setting, and it makes every server over that database hear
//! writes made behind its back: the suite runs in a database of its own ([`DATABASE`]),
//! created on the `TVIEWS_DATABASE_URL` cluster, so no other suite sharing that database
//! sees it. Needs a `pg_tviews` whose registry names types (`tviews.registry.typename`) and a role
//! that can create a database and set the superuser setting. Without `TVIEWS_DATABASE_URL` the
//! suite skips; on a `pg_tviews` without `typename` it fails.
//!
//! The cells that route the feed through a proxy while the pool connects directly need two
//! URLs, which a configuration cannot express (`build_server` opens both from
//! `database_url`): they build their server in-crate with `Server::new`. The other cells
//! build through `build_server`.
//!
//! **Execution engine:** `PostgreSQL` + `pg_tviews` · **Infrastructure:** `TVIEWS_DATABASE_URL`
//! · **Parallelism:** drops and recreates its own `p1589` schema in its own database → run
//! `--test-threads=1`. The DB-less lib runs skip this module by name; the integration leg
//! runs it.
#![cfg(feature = "rest")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code

use std::{sync::Arc, time::Duration};

use fraiseql_cli::commands::compile::{CompileOptions, compile_to_schema};
use fraiseql_core::{
    cache::tviews_feed::CHANNEL, db::postgres::PostgresAdapter, schema::CompiledSchema,
};
use fraiseql_test_support::wire::CountingProxy;
use serde_json::Value;
use tempfile::TempDir;

use crate::{Server, server_config::ServerConfig};

const SCHEMA: &str = "p1589";
/// The suite's own database, on the `TVIEWS_DATABASE_URL` cluster.
const DATABASE: &str = "fraiseql_p1589";
/// Post A and post B.
const POST_A: &str = "00000000-0000-0000-0000-00000000158a";
const POST_B: &str = "00000000-0000-0000-0000-00000000158b";
/// A's one comment.
const COMMENT_A: &str = "00000000-0000-0000-0000-0000000015ca";

fn tviews_database_url() -> Option<String> {
    std::env::var("TVIEWS_DATABASE_URL").ok().filter(|u| !u.is_empty())
}

async fn client(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

/// The URL of [`DATABASE`], created (publishing rows) on `url`'s cluster if it is not there.
async fn own_database(url: &str) -> String {
    let admin = client(url).await;
    let exists: bool = admin
        .query_one("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)", &[&DATABASE])
        .await
        .unwrap()
        .get(0);
    if !exists {
        admin.batch_execute(&format!("CREATE DATABASE {DATABASE}")).await.unwrap();
    }
    admin
        .batch_execute(&format!("ALTER DATABASE {DATABASE} SET pg_tviews.publish_changes = 'rows'"))
        .await
        .unwrap();
    let mut own = url::Url::parse(url).unwrap();
    own.set_path(&format!("/{DATABASE}"));
    own.to_string()
}

/// The database's `pg_tviews` names collections (`tviews.registry.typename`). One older than
/// the pinned image (`docker/pg-tviews`) would pass every test of the suite without running
/// one, so the suite fails on it instead.
async fn require_typename(url: &str) {
    let client = client(url).await;
    client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_tviews CASCADE;")
        .await
        .unwrap();
    let has: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass('tviews.registry') \
             AND attname = 'typename' AND NOT attisdropped)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        has,
        "pg_tviews in TVIEWS_DATABASE_URL has no tviews.registry.typename: run the pinned image \
         (docker/pg-tviews)"
    );
}

async fn provision(url: &str) {
    let client = client(url).await;
    client
        .batch_execute(include_str!("../../../fraiseql-cli/sql/helpers/mutation_response.sql"))
        .await
        .unwrap();
    for stmt in fraiseql_test_support::changelog::entity_change_log_provision_statements() {
        client.batch_execute(&stmt).await.unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    client
        .batch_execute(&format!(
            "CREATE EXTENSION IF NOT EXISTS pg_tviews CASCADE;
             -- A run that stopped before it gave it back (#1604).
             GRANT EXECUTE ON FUNCTION tviews.pg_tviews_count_feed_gaps() TO PUBLIC;
             DO $$ DECLARE t text; BEGIN
               FOR t IN SELECT schema || '.' || name FROM tviews.registry
                        WHERE schema = '{SCHEMA}' ORDER BY entity LOOP
                 PERFORM tviews.pg_tviews_drop(t);
               END LOOP; END $$;
             DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE TABLE {SCHEMA}.tb_p1589 (pk_p1589 int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                                             title text NOT NULL);
             CREATE TABLE {SCHEMA}.tb_c1589 (pk_c1589 int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                                             fk_p1589 int NOT NULL REFERENCES {SCHEMA}.tb_p1589,
                                             body text NOT NULL);
             INSERT INTO {SCHEMA}.tb_p1589 VALUES (1, '{POST_A}', 'A'), (2, '{POST_B}', 'B');
             INSERT INTO {SCHEMA}.tb_c1589 VALUES (1, '{COMMENT_A}', 1, 'first');
             -- The row `serve_as` writes to learn that the server's feed listens.
             CREATE TABLE {SCHEMA}.tb_s1589 (pk_s1589 int PRIMARY KEY, id uuid NOT NULL UNIQUE,
                                             mark text NOT NULL);
             INSERT INTO {SCHEMA}.tb_s1589 VALUES (1, gen_random_uuid(), 'unmarked');
             SELECT tviews.pg_tviews_create('{SCHEMA}.tv_p1589', $q$
               SELECT p.pk_p1589, p.id,
                      jsonb_build_object('id', p.id, 'pk_p1589', p.pk_p1589, 'title', p.title) AS data
               FROM {SCHEMA}.tb_p1589 p $q$);
             SELECT tviews.pg_tviews_create('{SCHEMA}.tv_c1589', $q$
               SELECT c.pk_c1589, c.id, c.fk_p1589,
                      jsonb_build_object('id', c.id, 'fk_p1589', c.fk_p1589, 'body', c.body) AS data
               FROM {SCHEMA}.tb_c1589 c JOIN {SCHEMA}.tb_p1589 p ON p.pk_p1589 = c.fk_p1589 $q$);
             SELECT tviews.pg_tviews_create('{SCHEMA}.tv_s1589', $q$
               SELECT s.pk_s1589, s.id,
                      jsonb_build_object('id', s.id, 'pk_s1589', s.pk_s1589, 'mark', s.mark) AS data
               FROM {SCHEMA}.tb_s1589 s $q$);
             CREATE TYPE {SCHEMA}.mutation_response AS (succeeded boolean,
               state_changed boolean, error_class text, status_detail text, http_status smallint,
               message text, entity_id uuid, entity_type text, entity jsonb,
               updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb);
             -- `p_count` comments on the post `p_id`, through FraiseQL (#1603). With
             -- `p_publish` off the transaction publishes nothing, so pg_tviews captures no
             -- collections for its report.
             CREATE FUNCTION {SCHEMA}.fn_add_comments(p_id uuid, p_body text, p_count int,
                                                       p_publish boolean)
               RETURNS SETOF {SCHEMA}.mutation_response LANGUAGE plpgsql AS $$
             DECLARE v_id uuid;
             BEGIN
               IF NOT p_publish THEN
                 PERFORM set_config('pg_tviews.publish_changes', 'off', true);
               END IF;
               INSERT INTO {SCHEMA}.tb_c1589
                 SELECT m.top + i, gen_random_uuid(), p.pk_p1589, p_body
                 FROM {SCHEMA}.tb_p1589 p,
                      (SELECT coalesce(max(pk_c1589), 0) AS top FROM {SCHEMA}.tb_c1589) m,
                      generate_series(1, p_count) i
                 WHERE p.id = p_id;
               SELECT id INTO v_id FROM {SCHEMA}.tb_c1589 ORDER BY pk_c1589 DESC LIMIT 1;
               RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 (SELECT data FROM {SCHEMA}.tv_c1589 WHERE id = v_id), v_id, 'Comment');
             END $$;"
        ))
        .await
        .unwrap();
}

fn fraiseql_toml() -> String {
    format!(
        r#"
[project]
name = "feed-1589"
version = "1.0.0"
database_target = "postgresql"

[rest]
enabled = true

[types.Post]
sql_source = "{SCHEMA}.tv_p1589"
fields.id = {{ type = "ID" }}
fields.pk_p1589 = {{ type = "Int" }}
fields.title = {{ type = "String" }}

[types.Post.relationships.comments]
target_type = "Comment"
cardinality = "OneToMany"
foreign_key = "fk_p1589"
referenced_key = "pk_p1589"

[types.Comment]
sql_source = "{SCHEMA}.tv_c1589"
fields.id = {{ type = "ID" }}
fields.fk_p1589 = {{ type = "Int" }}
fields.body = {{ type = "String" }}

[types.Sentinel]
sql_source = "{SCHEMA}.tv_s1589"
fields.id = {{ type = "ID" }}
fields.pk_s1589 = {{ type = "Int" }}
fields.mark = {{ type = "String" }}

[queries.sentinels]
return_type = "Sentinel"
return_array = true
sql_source = "{SCHEMA}.tv_s1589"

[queries.posts]
return_type = "Post"
return_array = true
sql_source = "{SCHEMA}.tv_p1589"

[queries.comments]
return_type = "Comment"
return_array = true
sql_source = "{SCHEMA}.tv_c1589"

[queries.post]
return_type = "Post"
return_array = false
sql_source = "{SCHEMA}.tv_p1589"

[[queries.post.args]]
name = "id"
type = "ID"
required = true

[mutations.addComments]
return_type = "Comment"
operation = "INSERT"
sql_source = "{SCHEMA}.fn_add_comments"
args = [
  {{ name = "id", type = "ID", required = true }},
  {{ name = "body", type = "String", required = true }},
  {{ name = "count", type = "Int", required = true }},
  {{ name = "publish", type = "Boolean", required = true }},
]
"#
    )
}

/// The document above, compiled against the database at `url` (which proves `Post.comments`
/// joins on `fk_p1589 = pk_p1589`, #1587), every query cached for 300 s.
async fn schema(url: Option<&str>) -> (CompiledSchema, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let toml_path = temp_dir.path().join("fraiseql.toml");
    std::fs::write(&toml_path, fraiseql_toml()).unwrap();
    let (compiled, _) = compile_to_schema(CompileOptions {
        skip_hash: true,
        database: url,
        ..CompileOptions::new(toml_path.to_str().unwrap())
    })
    .await
    .unwrap();
    let mut schema = CompiledSchema::from_json(&compiled.schema.to_json().unwrap(), false).unwrap();
    for query in &mut schema.queries {
        query.cache_ttl_seconds = Some(300);
    }
    schema.build_indexes();
    (schema, temp_dir)
}

/// The document this suite serves loads, checked with no database.
///
/// Every other test here needs a database before it builds the document, so without this
/// one a refusal of it would show only in a run that has one. Compiled without one, it
/// loads everything but what `compile --database` reads from the database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    schema(None).await;
}

struct Running {
    base:      String,
    url:       String,
    http:      reqwest::Client,
    _schema:   TempDir,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

async fn serve() -> Option<Running> {
    Box::pin(serve_with_feed_through(None)).await
}

/// [`serve`], its feed's connection (`database_url`) through `proxy` when given; its pool
/// connects directly.
async fn serve_with_feed_through(proxy: Option<&CountingProxy>) -> Option<Running> {
    Box::pin(serve_as(proxy, None)).await
}

/// [`serve_with_feed_through`], the server connecting as `role` when given: a role that is
/// not a superuser (password: its name), which may read the suite's schema and `tviews`.
async fn serve_as(proxy: Option<&CountingProxy>, role: Option<&str>) -> Option<Running> {
    let shared = tviews_database_url()?;
    require_typename(&shared).await;
    let url = own_database(&shared).await;
    provision(&url).await;
    let (schema, schema_dir) = schema(Some(&url)).await;
    let server_url = match role {
        None => url.clone(),
        Some(role) => {
            client(&url)
                .await
                .batch_execute(&format!(
                    "DO $$ BEGIN CREATE ROLE {role} LOGIN PASSWORD '{role}';
                       EXCEPTION WHEN duplicate_object THEN NULL; END $$;
                     GRANT USAGE ON SCHEMA {SCHEMA}, tviews TO {role};
                     GRANT SELECT ON ALL TABLES IN SCHEMA {SCHEMA}, tviews TO {role};"
                ))
                .await
                .unwrap();
            let mut as_role = url::Url::parse(&url).unwrap();
            as_role.set_username(role).unwrap();
            as_role.set_password(Some(role)).unwrap();
            as_role.to_string()
        },
    };
    let config = ServerConfig {
        database_url: server_url.clone(),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = match proxy {
        // One URL for the pool and the feed: built as the binary builds it.
        None => Box::pin(crate::build_server(config, schema.into())).await.unwrap(),
        // The feed through `proxy` and the pool direct: two URLs, which no configuration
        // expresses, so the adapter is the server's own.
        Some(proxy) => {
            let adapter = Arc::new(PostgresAdapter::new(&server_url).await.unwrap());
            let config = ServerConfig {
                database_url: proxy.url().to_string(),
                ..config
            };
            Box::pin(Server::new(config, schema, adapter, None)).await.unwrap()
        },
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let running = Running {
        base: format!("http://127.0.0.1:{port}"),
        url,
        http: reqwest::Client::new(),
        _schema: schema_dir,
        _shutdown: tx,
    };
    running.until_the_feed_listens().await;
    Some(running)
}

/// The read [`Running::until_the_feed_listens`] watches.
const SENTINELS: &str = "/rest/v1/sentinels?select=id,mark";

/// How long a server may take to start listening to the feed.
const FEED_LISTENS_WITHIN: Duration = Duration::from_secs(30);

impl Running {
    /// Return once the server's feed listens.
    ///
    /// The listener connects in the background, and when it starts listening it clears the
    /// cache: nothing written before was heard. A test that cached its reads before that
    /// clear would see them evicted by it, which a test asserting that a read was kept reads
    /// as a wrong eviction (#1955). So this caches the sentinel read, writes its row behind
    /// the server's back, and waits for the new value. Only the feed can evict that read:
    /// its clear when it starts listening, or the write's message once it listens. A fill
    /// that was not stored was refused by a clear, which before the feed listens is that
    /// same one. Either way it listens when the new value is seen.
    async fn until_the_feed_listens(&self) {
        assert!(shows(&self.get(SENTINELS).await, "unmarked"), "the sentinel is read");
        let mark = format!("listening-{}", uuid::Uuid::new_v4().simple());
        self.sql(&format!("UPDATE {SCHEMA}.tb_s1589 SET mark = '{mark}' WHERE pk_s1589 = 1"))
            .await;
        let start = std::time::Instant::now();
        while !shows(&self.get(SENTINELS).await, &mark) {
            assert!(
                start.elapsed() < FEED_LISTENS_WITHIN,
                "the server's feed did not start listening within {FEED_LISTENS_WITHIN:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn get(&self, path: &str) -> Value {
        let response = self.http.get(format!("{}{path}", self.base)).send().await.unwrap();
        assert!(response.status().is_success(), "{path}: {}", response.status());
        response.json().await.unwrap()
    }

    async fn sql(&self, statement: &str) {
        client(&self.url).await.batch_execute(statement).await.unwrap();
    }

    /// Set `column` of the base table `table`'s row `pk` (every row when `None`) to
    /// `behind`, in a write committed without publishing, so the server's cache keeps the old
    /// value: a read the cache serves still shows it, one the cache missed shows `behind`.
    ///
    /// The write goes through `pg_tviews` like any other: the TVIEW rows over `table` are
    /// refreshed, and only the change feed stays silent. Its transaction sets
    /// `pg_tviews.publish_changes = off` (`SET LOCAL`), which only a role allowed to set it
    /// can do, as a maintenance write by such a role does in a deployment. A role-level
    /// setting is not used: the server trusts the feed only when no role overrides it in the
    /// database (`PUBLISHING_PROBE`), since that role's writes would never be heard. This
    /// replaces editing the TVIEW row with `trg_tview_guard` disabled, which newer
    /// `pg_tviews` releases treat as a write they missed: the TVIEW is then marked invalid
    /// and refuses its reads.
    async fn write_behind(&self, table: &str, column: &str, pk: Option<i64>) {
        let pk_column = table.replacen("tb_", "pk_", 1);
        let filter = pk.map_or_else(String::new, |pk| format!(" WHERE {pk_column} = {pk}"));
        self.sql(&format!(
            "BEGIN;
             SET LOCAL pg_tviews.publish_changes = off;
             UPDATE {SCHEMA}.{table} SET {column} = 'behind'{filter};
             COMMIT;"
        ))
        .await;
    }

    /// Read `path` until `seen` holds, for up to five seconds: the feed is delivered
    /// after the write commits.
    async fn eventually(&self, path: &str, seen: impl Fn(&Value) -> bool) -> Value {
        let mut body = self.get(path).await;
        for _ in 0..50 {
            if seen(&body) {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            body = self.get(path).await;
        }
        panic!("{path} never changed: {body}");
    }
}

/// Every string in `body`, wherever it sits.
fn texts(body: &Value) -> Vec<String> {
    match body {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items.iter().flat_map(texts).collect(),
        Value::Object(map) => map.values().flat_map(texts).collect(),
        _ => Vec::new(),
    }
}

fn shows(body: &Value, text: &str) -> bool {
    texts(body).iter().any(|t| t == text)
}

const POSTS: &str = "/rest/v1/posts?select=id,title";
const POST_A_WITH_COMMENTS: &str = "/rest/v1/posts?select=id,title,comments(id,body)&title[eq]=A";
const COMMENTS: &str = "/rest/v1/comments?select=id,body";

/// Posts A and B with their comments, by id: a title filter would no longer match once
/// [`Running::cache_both_composed_reads`] renames them.
fn with_comments(post: &str) -> String {
    format!("/rest/v1/posts?select=id,title,comments(id,body)&id[eq]={post}")
}

impl Running {
    /// Run `addComments` through this server: `count` comments on `post`, the transaction
    /// publishing rows, or not.
    async fn add_comments(&self, post: &str, body: &str, count: u32, publish: bool) {
        let query = format!(
            "mutation {{ addComments(id: \"{post}\", body: \"{body}\", count: {count}, \
             publish: {publish}) {{ id }} }}"
        );
        let response: Value = self
            .http
            .post(format!("{}/graphql", self.base))
            .json(&serde_json::json!({ "query": query }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(response.get("errors").is_none(), "{response}");
    }

    /// Cache the composed reads of posts A and B, then rename both posts behind the server's
    /// back, which `pg_tviews` does not publish: a read served from the cache still shows the
    /// old titles, one the cache missed shows `behind`.
    async fn cache_both_composed_reads(&self) {
        assert!(shows(&self.get(&with_comments(POST_A)).await, "A"), "post A is read");
        assert!(shows(&self.get(&with_comments(POST_B)).await, "B"), "post B is read");
        self.write_behind("tb_p1589", "title", None).await;
        assert!(shows(&self.get(&with_comments(POST_A)).await, "A"), "A's read is cached");
        assert!(shows(&self.get(&with_comments(POST_B)).await, "B"), "B's read is cached");
    }
}

/// The feed session a test isolated its own write from (#1919).
struct IsolatedFeed {
    connections: u64,
}

/// Swallow `pg_tviews`' messages on [`CHANNEL`] through `proxy`, so that what a test sees is
/// its own write's eviction (#1603), not the feed's. The server's probe on its own channel
/// still arrives, so the session holds however long the test takes.
fn isolate_own_writes(proxy: &CountingProxy) -> IsolatedFeed {
    let connections = proxy.connections();
    proxy.drop_notifications_on(CHANNEL);
    IsolatedFeed { connections }
}

impl IsolatedFeed {
    /// The server kept the feed session it had: a lost one clears the whole cache, which
    /// would pass an "every read was evicted" assertion with no eviction by the write (#1919).
    fn assert_kept(&self, proxy: &CountingProxy) {
        assert_eq!(
            proxy.connections(),
            self.connections,
            "the server reconnected through the proxy while its write was isolated: its feed \
             session was lost, and the cache cleared with it"
        );
    }
}

/// #1603: a comment this server writes on post A evicts the composed reads listing A's
/// comments, by the collections `pg_tviews`' report names, and not post B's. Before, an own
/// write evicted every composed read of comments. The feed's messages are dropped first: A's
/// eviction is the write's own, at once, not the feed's.
#[tokio::test]
async fn a_comment_this_server_writes_evicts_the_composed_reads_of_its_post_only() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let proxy = CountingProxy::start(&own_database(&shared).await);
    let Some(server) = serve_with_feed_through(Some(&proxy)).await else {
        return;
    };
    server.cache_both_composed_reads().await;
    let feed = isolate_own_writes(&proxy);

    server.add_comments(POST_A, "own", 1, true).await;
    let post_a = server.get(&with_comments(POST_A)).await;
    let post_b = server.get(&with_comments(POST_B)).await;
    feed.assert_kept(&proxy);
    assert!(shows(&post_a, "own"), "post A's composed read was not evicted: {post_a}");
    assert!(
        shows(&post_b, "B"),
        "a comment on post A evicted post B's composed read: {post_b}"
    );
}

/// #1603: a transaction that does not publish rows captures no collections, so its report
/// cannot say which lists changed: the write evicts every composed read of comments, as
/// before.
#[tokio::test]
async fn a_write_that_captured_no_collections_evicts_every_composed_read_of_its_type() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let proxy = CountingProxy::start(&own_database(&shared).await);
    let Some(server) = serve_with_feed_through(Some(&proxy)).await else {
        return;
    };
    // Two writes publish nothing here, on different tables. The marker renames both posts
    // (`tb_p1589.title` = `behind`, behind the server's back); the subject
    // is this server's own comment on post A (`tb_c1589.body` = `unpublished`). Post B shows
    // `behind` only once its composed read is evicted, and that eviction is the subject's.
    server.cache_both_composed_reads().await;
    let feed = isolate_own_writes(&proxy);

    server.add_comments(POST_A, "unpublished", 1, false).await;
    let post_a = server.get(&with_comments(POST_A)).await;
    let post_b = server.get(&with_comments(POST_B)).await;
    feed.assert_kept(&proxy);
    assert!(
        shows(&post_a, "unpublished"),
        "post A's composed read was not evicted: {post_a}"
    );
    assert!(shows(&post_b, "behind"), "post B's composed read was not evicted: {post_b}");
}

/// #1603: more comments than the report lists (`max_updated_entities`, 500) put `Comment`
/// in `invalidated_types`, which stands for every collection of comments: post B's composed
/// read is evicted too.
#[tokio::test]
async fn a_report_that_cannot_list_a_types_rows_evicts_every_collection_of_it() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let proxy = CountingProxy::start(&own_database(&shared).await);
    let Some(server) = serve_with_feed_through(Some(&proxy)).await else {
        return;
    };
    server.cache_both_composed_reads().await;
    let feed = isolate_own_writes(&proxy);

    server.add_comments(POST_A, "many", 501, true).await;
    let post_a = server.get(&with_comments(POST_A)).await;
    let post_b = server.get(&with_comments(POST_B)).await;
    feed.assert_kept(&proxy);
    assert!(shows(&post_a, "many"), "post A's composed read was not evicted: {post_a}");
    assert!(shows(&post_b, "behind"), "post B's composed read was not evicted: {post_b}");
}

/// The guard on a TVIEW's table is on: a plain write to it is refused, so a TVIEW row
/// changes only when `pg_tviews` refreshes it from a base table.
#[tokio::test]
async fn a_write_to_a_tview_table_outside_pg_tviews_is_refused() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    let refused = client(&server.url)
        .await
        .batch_execute(&format!(
            "UPDATE {SCHEMA}.tv_p1589 SET data = data || '{{\"title\": \"behind\"}}'"
        ))
        .await
        .expect_err("a write to tv_p1589 from outside pg_tviews must be refused");
    assert_eq!(
        refused.code(),
        Some(&tokio_postgres::error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_write_the_server_did_not_run_evicts_the_reads_of_its_type() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    assert!(shows(&server.get(POSTS).await, "A"));
    server.write_behind("tb_p1589", "title", Some(1)).await;
    assert!(shows(&server.get(POSTS).await, "A"), "the read is cached");

    server
        .sql(&format!("UPDATE {SCHEMA}.tb_p1589 SET title = 'renamed' WHERE pk_p1589 = 1"))
        .await;
    server.eventually(POSTS, |body| shows(body, "renamed")).await;
}

#[tokio::test]
async fn a_comment_added_to_a_post_evicts_the_composed_read_of_that_post() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    assert!(shows(&server.get(POST_A_WITH_COMMENTS).await, "first"));
    server.write_behind("tb_c1589", "body", Some(1)).await;
    assert!(shows(&server.get(POST_A_WITH_COMMENTS).await, "first"), "the read is cached");

    server
        .sql(&format!(
            "INSERT INTO {SCHEMA}.tb_c1589 VALUES (2, gen_random_uuid(), 1, 'second')"
        ))
        .await;
    server.eventually(POST_A_WITH_COMMENTS, |body| shows(body, "second")).await;
}

#[tokio::test]
async fn a_comment_added_to_another_post_keeps_the_composed_read() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    assert!(shows(&server.get(POST_A_WITH_COMMENTS).await, "first"));
    assert!(shows(&server.get(COMMENTS).await, "first"));
    server.write_behind("tb_c1589", "body", Some(1)).await;

    server
        .sql(&format!(
            "INSERT INTO {SCHEMA}.tb_c1589 VALUES (3, gen_random_uuid(), 2, 'on B')"
        ))
        .await;
    // The list of every comment is evicted, so the message has been applied…
    server.eventually(COMMENTS, |body| shows(body, "on B")).await;
    // …and post A's comments, which it did not change, are still served from the cache.
    assert!(
        shows(&server.get(POST_A_WITH_COMMENTS).await, "first"),
        "a comment of post B evicted post A's composed read"
    );
}

#[tokio::test]
async fn a_role_that_does_not_publish_keeps_the_feed_off() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let url = own_database(&shared).await;
    provision(&url).await;
    let (schema, _dir) = schema(Some(&url)).await;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let catalog = || fraiseql_core::cache::tviews_feed::read_feed_catalog(&adapter, &schema);
    assert!(catalog().await.unwrap().is_some(), "the database publishes rows");

    // Another writer's role turns publishing off: its writes would never be heard.
    let admin = client(&url).await;
    admin
        .batch_execute(&format!(
            "DROP ROLE IF EXISTS p1589_writer; CREATE ROLE p1589_writer;
             ALTER ROLE p1589_writer IN DATABASE {DATABASE} SET pg_tviews.publish_changes = 'off';"
        ))
        .await
        .unwrap();
    let refused = catalog().await.unwrap();
    admin
        .batch_execute(&format!(
            "ALTER ROLE p1589_writer IN DATABASE {DATABASE} RESET pg_tviews.publish_changes;
             DROP ROLE p1589_writer;"
        ))
        .await
        .unwrap();
    assert!(refused.is_none(), "a role that does not publish must keep the feed off");
}

/// A TVIEW in a schema the server's role cannot use leaves the feed's catalog as it is
/// (#1952): the role reads the views of each type that the owner reads, rather than failing.
#[tokio::test]
async fn a_tview_in_a_schema_the_role_cannot_use_leaves_the_feed_catalog() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let url = own_database(&shared).await;
    provision(&url).await;
    let (schema, _dir) = schema(Some(&url)).await;
    let role = "p1589_reader";
    client(&url)
        .await
        .batch_execute(&format!(
            "DO $$ DECLARE t text; BEGIN
               FOR t IN SELECT schema || '.' || name FROM tviews.registry
                        WHERE schema = 'p1589_hidden' LOOP
                 PERFORM tviews.pg_tviews_drop(t);
               END LOOP; END $$;
             DROP SCHEMA IF EXISTS p1589_hidden CASCADE;
             CREATE SCHEMA p1589_hidden;
             CREATE TABLE p1589_hidden.tb_h1589 (pk_h1589 int PRIMARY KEY, id uuid NOT NULL);
             SELECT tviews.pg_tviews_create('p1589_hidden.tv_h1589', $q$
               SELECT h.pk_h1589, h.id, jsonb_build_object('id', h.id) AS data
               FROM p1589_hidden.tb_h1589 h $q$);
             DO $$ BEGIN CREATE ROLE {role} LOGIN PASSWORD '{role}';
               EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             GRANT USAGE ON SCHEMA {SCHEMA}, tviews TO {role};
             GRANT SELECT ON ALL TABLES IN SCHEMA {SCHEMA}, tviews TO {role};"
        ))
        .await
        .unwrap();
    let mut as_role = url::Url::parse(&url).unwrap();
    as_role.set_username(role).unwrap();
    as_role.set_password(Some(role)).unwrap();

    let owner = PostgresAdapter::new(&url).await.unwrap();
    let reader = PostgresAdapter::new(as_role.as_str()).await.unwrap();
    let read = |adapter| fraiseql_core::cache::tviews_feed::read_feed_catalog(adapter, &schema);
    let owners = read(&owner).await.unwrap().expect("the database publishes rows");
    let readers = read(&reader)
        .await
        .unwrap_or_else(|e| panic!("the role's read of the catalog: {e}"))
        .expect("the database publishes rows");
    assert!(!owners.type_views.is_empty(), "the suite's types are read: {owners:?}");
    assert_eq!(readers.type_views, owners.type_views);
}

/// A feed whose connection stops delivering (a half-open TCP connection, a stalled listener)
/// would pass for a live one: writes made behind the server's back stay cached. The
/// listener's heartbeat notices its probe is not heard back, and clears the cache.
#[tokio::test]
async fn a_feed_that_stops_delivering_is_noticed() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let proxy = CountingProxy::start(&own_database(&shared).await);
    let Some(server) = serve_with_feed_through(Some(&proxy)).await else {
        return;
    };
    assert!(shows(&server.get(POSTS).await, "A"));
    server
        .sql(&format!("UPDATE {SCHEMA}.tb_p1589 SET title = 'heard' WHERE pk_p1589 = 1"))
        .await;
    server.eventually(POSTS, |body| shows(body, "heard")).await;

    proxy.drop_notifications(true);
    server
        .sql(&format!("UPDATE {SCHEMA}.tb_p1589 SET title = 'unheard' WHERE pk_p1589 = 1"))
        .await;
    let start = std::time::Instant::now();
    loop {
        if shows(&server.get(POSTS).await, "unheard") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "the feed went silent and the server kept serving its cache"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The most NOTIFY queue pages the suite fills: the pinned image runs 128, a megabyte. A
/// PostgreSQL left at its default (eight gigabytes) cannot be filled by a test.
const MAX_QUEUE_PAGES: i64 = 4096;

/// A session that holds the cluster's NOTIFY queue: it listens, and sits in a transaction,
/// so no notification sent after it began is ever freed. Dropping it ends the session and
/// frees the queue.
struct QueueHold {
    _session: tokio_postgres::Client,
}

impl QueueHold {
    /// Hold the queue of `url`'s cluster, then fill it past 90 %.
    async fn fill(url: &str) -> Self {
        let hold = client(url).await;
        // Two statements: a LISTEN sent with the BEGIN would join its transaction, and a
        // session listens only once its LISTEN commits.
        hold.batch_execute("LISTEN p1604_hold").await.unwrap();
        hold.batch_execute("BEGIN; SELECT 1").await.unwrap();
        let filler = client(url).await;
        let pages: i64 = filler
            .query_one("SELECT current_setting('max_notify_queue_pages')::bigint", &[])
            .await
            .unwrap()
            .get(0);
        assert!(
            pages <= MAX_QUEUE_PAGES,
            "max_notify_queue_pages is {pages}: run the pinned image (docker/pg-tviews), \
             whose queue this suite can fill"
        );
        for _ in 0..pages {
            let usage: f64 = filler
                .query_one("SELECT pg_notification_queue_usage()", &[])
                .await
                .unwrap()
                .get(0);
            if usage > 0.91 {
                return Self { _session: hold };
            }
            filler
                .batch_execute(
                    "SELECT pg_notify('p1604_fill', repeat('x', 7900) || i) \
                     FROM generate_series(1, 8) i",
                )
                .await
                .unwrap();
        }
        panic!("the NOTIFY queue did not fill: is another session freeing it?");
    }
}

/// #1604: while the NOTIFY queue is over 90 % full (a listener somewhere stopped reading),
/// `pg_tviews` commits transactions without publishing them, and counts them
/// (`tviews.pg_tviews_count_feed_gaps()`). A server that stays connected would never hear
/// the write: it reads the count on its heartbeat and clears its cache when it moved.
#[tokio::test]
async fn a_write_committed_unpublished_clears_the_cache_on_the_next_heartbeat() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    assert!(shows(&server.get(POSTS).await, "A"), "post A is read");
    server.write_behind("tb_p1589", "title", Some(1)).await;
    assert!(shows(&server.get(POSTS).await, "A"), "the read is cached");

    let hold = QueueHold::fill(&server.url).await;
    let gaps = || async {
        let gaps: i64 = client(&server.url)
            .await
            .query_one("SELECT tviews.pg_tviews_count_feed_gaps()", &[])
            .await
            .unwrap()
            .get(0);
        gaps
    };
    let before = gaps().await;
    server
        .sql(&format!(
            "UPDATE {SCHEMA}.tb_p1589 SET title = 'unpublished' WHERE pk_p1589 = 1"
        ))
        .await;
    let after = gaps().await;

    // Two heartbeats (5 s each) and some slack.
    let start = std::time::Instant::now();
    let mut evicted = false;
    while start.elapsed() < Duration::from_secs(15) {
        if shows(&server.get(POSTS).await, "unpublished") {
            evicted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    drop(hold);
    assert_eq!(after, before + 1, "pg_tviews committed the write unpublished");
    assert!(evicted, "a write committed unpublished stayed cached past two heartbeats");
}

/// #1604: a read of the count that fails for another reason than "cannot tell" (here the
/// server's role may no longer execute it) ends the session, as a lost connection does: the
/// cache is cleared, since what the session missed is unknown.
#[tokio::test]
async fn a_count_the_server_cannot_read_ends_its_session() {
    let Some(server) = Box::pin(serve_as(None, Some("p1604_server"))).await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    assert!(shows(&server.get(POSTS).await, "A"), "post A is read");
    server.write_behind("tb_p1589", "title", Some(1)).await;
    assert!(shows(&server.get(POSTS).await, "A"), "the read is cached");

    server
        .sql("REVOKE EXECUTE ON FUNCTION tviews.pg_tviews_count_feed_gaps() FROM PUBLIC")
        .await;
    let start = std::time::Instant::now();
    let mut cleared = false;
    while start.elapsed() < Duration::from_secs(15) {
        if shows(&server.get(POSTS).await, "behind") {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    server
        .sql("GRANT EXECUTE ON FUNCTION tviews.pg_tviews_count_feed_gaps() TO PUBLIC")
        .await;
    assert!(cleared, "the count could not be read, and the session went on with its cache");
}

/// `post(id:)` reads one row of `tv_p1589` by its id (#1576): the feed evicts it by the rows
/// it names, so a write to post B, made behind the server's back, leaves post A cached.
#[tokio::test]
async fn the_feed_evicts_the_reads_by_id_of_the_rows_it_names_only() {
    let Some(server) = serve().await else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    let title = |id: &str| format!("{{ post(id: \"{id}\") {{ title }} }}");
    let read = |id: &str| {
        let query = title(id);
        let server = &server;
        async move {
            let body: Value = server
                .http
                .post(format!("{}/graphql", server.base))
                .json(&serde_json::json!({ "query": query }))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(body.get("errors").is_none(), "{body}");
            body["data"]["post"]["title"].as_str().unwrap_or_default().to_string()
        }
    };
    assert_eq!(read(POST_A).await, "A");
    assert_eq!(read(POST_B).await, "B");
    // Unpublished edits of the TVIEW rows: a read served from the cache does not show them.
    server.write_behind("tb_p1589", "title", None).await;
    assert_eq!(read(POST_A).await, "A", "post A is cached");
    assert_eq!(read(POST_B).await, "B", "post B is cached");

    server
        .sql(&format!("UPDATE {SCHEMA}.tb_p1589 SET title = 'renamed' WHERE pk_p1589 = 2"))
        .await;
    let mut seen = String::new();
    for _ in 0..50 {
        seen = read(POST_B).await;
        if seen == "renamed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen, "renamed", "post B is evicted by the feed");
    assert_eq!(read(POST_A).await, "A", "post A, which the feed did not name, is still cached");
}

/// A server whose feed starts listening late is served once it listens (#1955). Its feed
/// connection is refused until a second and a half after the feed first tries it; the
/// reads cached once [`serve`] returns are then not evicted by the clear the feed makes
/// when it starts listening, so a comment on post B leaves post A's composed read cached.
#[tokio::test]
async fn a_feed_that_listens_late_is_waited_for() {
    let Some(shared) = tviews_database_url() else {
        eprintln!("skipping: TVIEWS_DATABASE_URL not set");
        return;
    };
    require_typename(&shared).await;
    let proxy = Arc::new(CountingProxy::start(&own_database(&shared).await));
    proxy.sever();
    // From the feed's first attempt, not from now: building the server takes longer than
    // the hold, and a hold that ended before the server started would hold nothing.
    let held = Arc::clone(&proxy);
    let restored = tokio::spawn(async move {
        while held.refused() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        held.restore();
    });
    let Some(server) = serve_with_feed_through(Some(&proxy)).await else {
        return;
    };
    assert!(restored.is_finished(), "serve returned before the feed could listen");

    assert!(shows(&server.get(POST_A_WITH_COMMENTS).await, "first"));
    assert!(shows(&server.get(COMMENTS).await, "first"));
    server.write_behind("tb_c1589", "body", Some(1)).await;
    server
        .sql(&format!(
            "INSERT INTO {SCHEMA}.tb_c1589 VALUES (3, gen_random_uuid(), 2, 'on B')"
        ))
        .await;
    server.eventually(COMMENTS, |body| shows(body, "on B")).await;
    assert!(
        shows(&server.get(POST_A_WITH_COMMENTS).await, "first"),
        "the clear the feed made when it started listening evicted post A's composed read"
    );
}
