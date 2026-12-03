use std::sync::Arc;

use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;

use super::wire_policy;
use crate::routes::graphql::AppState;

/// A served Flight service builds its principals with the schema's tenant claim, as
/// every other transport does.
#[test]
fn a_served_flight_service_builds_principals_with_the_schemas_tenant_claim() {
    let schema = CompiledSchema::default();
    let tenant_claim = schema.tenant_claim().to_string();
    let app = AppState::new(Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new()))));
    let mut service = fraiseql_arrow::FraiseQLFlightService::new();
    wire_policy(&mut service, app);
    assert_eq!(service.tenant_claim(), Some(tenant_claim.as_str()));
}

/// The served Flight surface consults the server's revocation store: a token the store
/// refuses opens no session, and a session ends once its token is revoked.
///
/// Boots the real server with its Flight service (`Server::with_flight_service`, then
/// `serve_with_shutdown`, the binary's entry point and the one Flight is started from,
/// through `wire_policy`) and drives it with a Flight client over a real socket. The store is the
/// server's own `TokenRevocationManager`, so what Flight refuses is what `/graphql` refuses.
#[cfg(feature = "auth")]
#[allow(clippy::unwrap_used, clippy::panic)] // Reason: test module, a failed setup must fail loudly
mod revocation_e2e {
    use std::sync::Arc;

    use fraiseql_arrow::arrow_flight::{
        Action, HandshakeRequest, flight_service_client::FlightServiceClient,
    };
    use tonic::{Code, transport::Channel};

    use crate::{
        Server,
        server_config::ServerConfig,
        testing::idp::TestIdp,
        token_revocation::{InMemoryRevocationStore, TokenRevocationManager},
    };

    const SECRET: &str = "flight-revocation-e2e-session-key";
    const SUBJECT: &str = "flight-e2e-subject";

    struct Served {
        manager: Arc<TokenRevocationManager>,
        flight:  FlightServiceClient<Channel>,
        _stop:   tokio::sync::oneshot::Sender<()>,
        /// Serves the keys the server's validator fetches, for as long as the test runs.
        idp:     TestIdp,
    }

    /// The server, with `require_jti` as given, serving Flight on a free port.
    async fn served(require_jti: bool) -> Served {
        let idp = TestIdp::start().await;
        let manager = Arc::new(TokenRevocationManager::new(
            Arc::new(InMemoryRevocationStore::new()),
            require_jti,
            false,
            3600,
        ));
        // Both ports are the system's choice, bound by the server itself: a port taken by
        // binding and dropping a socket could be bound by another test in between, and the
        // client would then talk to that test's server.
        let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let config = ServerConfig {
            cors_enabled: false,
            bind_addr: any_port,
            flight_bind_addr: any_port,
            ..ServerConfig::default()
        };
        let mut service = fraiseql_arrow::FraiseQLFlightService::new().with_session_secret(SECRET);
        service.set_oidc_validator(idp.validator(false));
        let server = Box::pin(Server::with_flight_service(
            config,
            fraiseql_core::schema::CompiledSchema::new(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
            None,
            Some(service),
        ))
        .await
        .unwrap()
        .with_revocation_manager(Arc::clone(&manager));
        let flight_bound = Arc::clone(&server.flight_bound_addr);

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            server
                .serve_with_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .expect("the server serves");
        });

        // The address is set once Flight's socket listens, so one connect follows. It is
        // read from the `OnceLock` the server already shares, polled with a bound: a Flight
        // that cannot bind never sets it, so an awaitable would need the same bound, and
        // making the server's field one would change it for a test's wait.
        let mut waits = 0;
        let flight_addr = loop {
            match flight_bound.get() {
                Some(addr) => break *addr,
                None if waits < 500 => {
                    waits += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                },
                None => panic!("Flight never bound a port within 10s"),
            }
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{flight_addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap_or_else(|e| panic!("Flight listens on {flight_addr} but refused: {e}"));
        let flight = FlightServiceClient::new(channel);
        Served {
            manager,
            flight,
            _stop: stop,
            idp,
        }
    }

    /// Handshake with `bearer`: the session token, or the refusal.
    async fn handshake(
        flight: &mut FlightServiceClient<Channel>,
        bearer: &str,
    ) -> Result<String, tonic::Status> {
        let request = tokio_stream::iter(vec![HandshakeRequest {
            protocol_version: 0,
            payload:          format!("Bearer {bearer}").into_bytes().into(),
        }]);
        let mut responses = flight.handshake(request).await?.into_inner();
        let response = responses.message().await?.expect("a handshake answer");
        Ok(String::from_utf8(response.payload.to_vec()).unwrap())
    }

    async fn health(
        flight: &mut FlightServiceClient<Channel>,
        session: &str,
    ) -> Result<(), tonic::Status> {
        let mut request = tonic::Request::new(Action {
            r#type: "HealthCheck".to_string(),
            body:   Vec::new().into(),
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {session}").parse().unwrap());
        flight.do_action(request).await.map(|_| ())
    }

    fn assert_refused(result: Result<impl std::fmt::Debug, tonic::Status>, reason: &str) {
        let status = result.expect_err("refused");
        assert_eq!(status.code(), Code::Unauthenticated, "{status:?}");
        assert_eq!(status.message(), reason, "worded as the HTTP transports word it");
    }

    #[tokio::test]
    async fn a_revoked_token_opens_no_session() {
        let mut served = served(false).await;
        served.manager.revoke("j-revoked", 3600).await.unwrap();
        assert_refused(
            handshake(&mut served.flight, &served.idp.token(SUBJECT, "j-revoked")).await,
            "Token has been revoked",
        );
    }

    #[tokio::test]
    async fn a_session_ends_when_its_token_is_revoked() {
        let mut served = served(false).await;
        let session = handshake(&mut served.flight, &served.idp.token(SUBJECT, "j-live"))
            .await
            .expect("a live token opens a session");
        health(&mut served.flight, &session).await.expect("the session is served");

        served.manager.revoke("j-live", 3600).await.unwrap();
        assert_refused(health(&mut served.flight, &session).await, "Token has been revoked");
    }

    /// Parity with HTTP: a token without a `jti`, where the store requires one.
    #[tokio::test]
    async fn a_token_without_jti_is_refused_where_one_is_required() {
        let mut served = served(true).await;
        let now = fraiseql_time::Timestamp::now().as_second();
        assert_refused(
            handshake(&mut served.flight, &served.idp.token_with(SUBJECT, None, now)).await,
            "Token lacks required jti claim",
        );
        // An empty `jti` is no `jti`, as on HTTP.
        assert_refused(
            handshake(&mut served.flight, &served.idp.token_with(SUBJECT, Some(""), now)).await,
            "Token lacks required jti claim",
        );
    }

    /// Parity with HTTP: a token without a `jti`, where none is required, is admitted, and
    /// still ends with its subject's revoke-all.
    #[tokio::test]
    async fn a_token_without_jti_ends_with_its_subjects_revoke_all() {
        let mut served = served(false).await;
        let issued = fraiseql_time::Timestamp::now().as_second() - 60;
        let session = handshake(&mut served.flight, &served.idp.token_with(SUBJECT, None, issued))
            .await
            .expect("no jti, none required: admitted");
        health(&mut served.flight, &session).await.expect("served");

        served.manager.revoke_all_for_user(SUBJECT).await.unwrap();
        assert_refused(health(&mut served.flight, &session).await, "Token has been revoked");
        assert_refused(
            handshake(&mut served.flight, &served.idp.token_with(SUBJECT, None, issued)).await,
            "Token has been revoked",
        );
    }
}

/// What the served Flight surface owes every call besides admission: the server's request
/// timeout, and its rate limits, read by the rule HTTP and gRPC read them by. The handshake
/// and a call without a session are charged to the client address; a session call is
/// charged to its user, never to the address as well. The limiter is the server's own, so
/// a user's budget is one budget across HTTP and Flight.
///
/// The in-memory limiter has no clock seam, so a test that needs two calls inside one
/// refill period boots a fresh server for each attempt (fresh buckets) and measures the
/// calls: an attempt that took a refill period or longer proves nothing either way and is
/// redone, up to [`ATTEMPTS`].
#[cfg(feature = "auth")]
#[allow(clippy::unwrap_used, clippy::panic)] // Reason: test module, a failed setup must fail loudly
mod limits_e2e {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use fraiseql_arrow::arrow_flight::{
        Action, HandshakeRequest, Ticket, flight_service_client::FlightServiceClient,
    };
    use fraiseql_core::schema::{CompiledSchema, RateLimitingSecurityConfig};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use tonic::{Code, transport::Channel};

    use crate::{
        Server, middleware::ServerRateLimitingConfig, server_config::ServerConfig,
        testing::idp::TestIdp,
    };

    const SECRET: &str = "flight-limits-e2e-session-key";
    /// How often an attempt too slow to tell is redone before the test fails.
    const ATTEMPTS: usize = 5;
    /// The refill period of a bucket of one token at one request per second.
    const REFILL: Duration = Duration::from_secs(1);
    /// Many tokens a second: a bucket that is never the one refusing.
    const UNLIMITED: u32 = 1_000_000;

    struct Served {
        flight: FlightServiceClient<Channel>,
        http:   String,
        idp:    TestIdp,
        _stop:  tokio::sync::oneshot::Sender<()>,
    }

    /// Rate limiting on, one token per bucket, `per_ip` and `per_user` a second, proxy
    /// headers trusted from `trusted` when it is `Some`.
    fn limits(per_ip: u32, per_user: u32, trusted: Option<&[&str]>) -> ServerRateLimitingConfig {
        ServerRateLimitingConfig {
            policy:                RateLimitingSecurityConfig {
                enabled: true,
                requests_per_second: per_ip,
                requests_per_second_per_user: Some(per_user),
                burst_size: 1,
                trust_proxy_headers: trusted.is_some(),
                trusted_proxy_cidrs: trusted
                    .map(|cidrs| cidrs.iter().map(|c| (*c).to_string()).collect()),
                ..RateLimitingSecurityConfig::default()
            },
            cleanup_interval_secs: 300,
        }
    }

    /// A schema with one list query, `orders`, over `v_order`.
    fn schema() -> CompiledSchema {
        CompiledSchema::from_json(
            &serde_json::json!({
                "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
                "types": [{"name": "Order", "sql_source": "v_order",
                           "fields": [{"name": "id", "field_type": "ID", "nullable": false}]}],
                "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                             "nullable": false, "sql_source": "v_order", "arguments": []}]
            })
            .to_string(),
            false,
        )
        .unwrap()
    }

    /// The server serving HTTP and Flight, as the binary serves them, with `adjust`
    /// applied to its configuration and `adapter` under it.
    async fn served(adjust: impl FnOnce(&mut ServerConfig), adapter: FailingAdapter) -> Served {
        let idp = TestIdp::start().await;
        let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        // Flight starts only from the binary's entry point, which binds the HTTP port itself,
        // so the port is chosen here: one the system just handed out and released.
        let http_addr = std::net::TcpListener::bind(any_port).unwrap().local_addr().unwrap();
        let mut config = ServerConfig {
            cors_enabled: false,
            bind_addr: http_addr,
            flight_bind_addr: any_port,
            auth: Some(idp.oidc_config(false)),
            ..ServerConfig::default()
        };
        adjust(&mut config);
        let mut service = fraiseql_arrow::FraiseQLFlightService::new().with_session_secret(SECRET);
        service.set_oidc_validator(idp.validator(false));
        let server = Box::pin(Server::with_flight_service(
            config,
            schema(),
            Arc::new(adapter),
            None,
            Some(service),
        ))
        .await
        .unwrap();
        let flight_bound = Arc::clone(&server.flight_bound_addr);
        let http = format!("http://{http_addr}");

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            server
                .serve_with_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .expect("the server serves");
        });

        let mut waits = 0;
        let flight_addr = loop {
            match flight_bound.get() {
                Some(addr) => break *addr,
                None if waits < 500 => {
                    waits += 1;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                },
                None => panic!("Flight never bound a port within 10s"),
            }
        };
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{flight_addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Served {
            flight: FlightServiceClient::new(channel),
            http,
            idp,
            _stop: stop,
        }
    }

    /// Handshake as `sub`, through a proxy that says the client is `forwarded_for` when it
    /// is `Some`: the session token, or the refusal.
    async fn handshake(
        served: &mut Served,
        sub: &str,
        forwarded_for: Option<&str>,
    ) -> Result<String, tonic::Status> {
        let bearer = served.idp.token(sub, &uuid::Uuid::new_v4().to_string());
        let mut request = tonic::Request::new(tokio_stream::iter(vec![HandshakeRequest {
            protocol_version: 0,
            payload:          format!("Bearer {bearer}").into_bytes().into(),
        }]));
        if let Some(client) = forwarded_for {
            request.metadata_mut().insert("x-forwarded-for", client.parse().unwrap());
        }
        let mut responses = served.flight.handshake(request).await?.into_inner();
        let response = responses.message().await?.expect("a handshake answer");
        Ok(String::from_utf8(response.payload.to_vec()).unwrap())
    }

    /// A session call: the health action over `session`.
    async fn health(served: &mut Served, session: &str) -> Result<(), tonic::Status> {
        health_from(served, session, None).await
    }

    /// The health action over `session`, through a proxy that says the client is
    /// `forwarded_for` when it is `Some`.
    async fn health_from(
        served: &mut Served,
        session: &str,
        forwarded_for: Option<&str>,
    ) -> Result<(), tonic::Status> {
        let mut request = tonic::Request::new(Action {
            r#type: "HealthCheck".to_string(),
            body:   Vec::new().into(),
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {session}").parse().unwrap());
        if let Some(client) = forwarded_for {
            request.metadata_mut().insert("x-forwarded-for", client.parse().unwrap());
        }
        served.flight.do_action(request).await.map(|_| ())
    }

    /// Refused by the limit that names `which` ("address" or "user").
    fn assert_limited(result: Result<impl std::fmt::Debug, tonic::Status>, which: &str) {
        let status = result.expect_err("served past the limit");
        assert_eq!(status.code(), Code::ResourceExhausted, "{status:?}");
        assert!(status.message().contains(which), "refused by another limit: {status:?}");
    }

    /// Run `attempt`, which boots its own server and checks its outcome when it finished
    /// inside a refill period, until one did.
    async fn within_refill<F, Fut>(mut attempt: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<Duration>>,
    {
        for _ in 0..ATTEMPTS {
            match attempt().await {
                Some(elapsed) if elapsed < REFILL => return,
                _ => {},
            }
        }
        panic!("every attempt took a refill period or longer: the limit was never tested");
    }

    /// `[server] request_timeout_secs` bounds a Flight call: one whose read never
    /// finishes ends with a status, not a wait without end. The test's own bound of 30 s
    /// is only the failure detector.
    #[tokio::test]
    async fn a_flight_call_is_bounded_by_the_request_timeout() {
        let mut served = served(
            |config| config.request_timeout_secs = Some(1),
            FailingAdapter::new().stalling_reads(),
        )
        .await;
        let session = handshake(&mut served, "timeout-subject", None).await.unwrap();
        let ticket = serde_json::json!({ "type": "GraphQLQuery", "query": "{ orders { id } }" });
        let mut request = tonic::Request::new(Ticket {
            ticket: ticket.to_string().into_bytes().into(),
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {session}").parse().unwrap());
        let call = async {
            let mut stream = served.flight.do_get(request).await?.into_inner();
            while stream.message().await?.is_some() {}
            Ok::<_, tonic::Status>(())
        };
        let ended = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .expect("the call ran on past the request timeout");
        ended.expect_err("a read that never finishes answered");
    }

    /// The handshake is charged to the client address: one token a second, the second
    /// handshake from the same address is refused.
    #[tokio::test]
    async fn a_handshake_is_charged_to_the_client_address() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, None)),
                FailingAdapter::new(),
            )
            .await;
            let start = Instant::now();
            handshake(&mut served, "a", None).await.expect("the first handshake is served");
            let second = handshake(&mut served, "b", None).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_limited(second, "address");
            }
            Some(elapsed)
        })
        .await;
    }

    /// A session call is charged to its user: one token a second, the user's second call
    /// is refused.
    #[tokio::test]
    async fn a_session_call_is_charged_to_its_user() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(UNLIMITED, 1, None)),
                FailingAdapter::new(),
            )
            .await;
            let session = handshake(&mut served, "u", None).await.unwrap();
            let start = Instant::now();
            health(&mut served, &session).await.expect("the first call is served");
            let second = health(&mut served, &session).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_limited(second, "user");
            }
            Some(elapsed)
        })
        .await;
    }

    /// The wait a refusal names, in its `retry-after-ms` metadata.
    fn retry_after_ms(result: Result<impl std::fmt::Debug, tonic::Status>) -> Option<String> {
        let status = result.expect_err("served past the limit");
        retry_after_ms_of(&status)
    }

    /// [`retry_after_ms`] of a refusal already in hand.
    fn retry_after_ms_of(status: &tonic::Status) -> Option<String> {
        status
            .metadata()
            .get("retry-after-ms")
            .map(|value| value.to_str().expect("an ASCII wait").to_string())
    }

    /// An address refusal names the limiter's wait, as HTTP's `Retry-After` does: one
    /// token a second refills in 1 s, so 1000 ms.
    #[tokio::test]
    async fn an_address_refusal_names_the_wait() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, None)),
                FailingAdapter::new(),
            )
            .await;
            let start = Instant::now();
            handshake(&mut served, "a", None).await.expect("the first handshake is served");
            let second = handshake(&mut served, "b", None).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_eq!(retry_after_ms(second).as_deref(), Some("1000"));
            }
            Some(elapsed)
        })
        .await;
    }

    /// A user refusal names the limiter's wait, as HTTP's `Retry-After` does: one token
    /// a second refills in 1 s, so 1000 ms.
    #[tokio::test]
    async fn a_user_refusal_names_the_wait() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(UNLIMITED, 1, None)),
                FailingAdapter::new(),
            )
            .await;
            let session = handshake(&mut served, "u", None).await.unwrap();
            let start = Instant::now();
            health(&mut served, &session).await.expect("the first call is served");
            let second = health(&mut served, &session).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_eq!(retry_after_ms(second).as_deref(), Some("1000"));
            }
            Some(elapsed)
        })
        .await;
    }

    /// A session call is not also charged to the address: with the address's one token
    /// spent (a second handshake from it is refused), a session call from the same
    /// address is still served.
    #[tokio::test]
    async fn a_session_call_does_not_spend_the_address_budget() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, None)),
                FailingAdapter::new(),
            )
            .await;
            let start = Instant::now();
            let session = handshake(&mut served, "u", None).await.unwrap();
            let refused = handshake(&mut served, "other", None).await;
            let call = health(&mut served, &session).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_limited(refused, "address");
                call.expect("a session call was charged to the spent address budget");
            }
            Some(elapsed)
        })
        .await;
    }

    /// The user's budget is one budget across transports: an HTTP request spends it, and
    /// the same user's Flight call right after is refused.
    #[tokio::test]
    async fn a_users_budget_is_shared_by_http_and_flight() {
        within_refill(|| async {
            let mut served = served(
                |c| c.rate_limiting = Some(limits(UNLIMITED, 1, None)),
                FailingAdapter::new(),
            )
            .await;
            let session = handshake(&mut served, "shared", None).await.unwrap();
            let bearer = served.idp.token("shared", "j-http");
            let start = Instant::now();
            let http = reqwest::Client::new()
                .post(format!("{}/graphql", served.http))
                .bearer_auth(bearer)
                .json(&serde_json::json!({ "query": "{ __typename }" }))
                .send()
                .await
                .unwrap();
            assert_ne!(http.status(), 429, "the HTTP request was itself refused");
            let flight = health(&mut served, &session).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_limited(flight, "user");
            }
            Some(elapsed)
        })
        .await;
    }

    /// Behind a trusted proxy the address is the client the proxy names: two clients
    /// behind one proxy have a budget each, and one client's second handshake is refused.
    #[tokio::test]
    async fn behind_a_trusted_proxy_the_forwarded_client_is_charged() {
        within_refill(|| async {
            let trusted = ["127.0.0.1/32"];
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, Some(&trusted))),
                FailingAdapter::new(),
            )
            .await;
            let start = Instant::now();
            handshake(&mut served, "a", Some("203.0.113.1")).await.expect("client one");
            let other = handshake(&mut served, "b", Some("203.0.113.2")).await;
            let again = handshake(&mut served, "c", Some("203.0.113.1")).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                other.expect("a second client behind the proxy shared the first one's budget");
                assert_limited(again, "address");
            }
            Some(elapsed)
        })
        .await;
    }

    /// A call whose token is not a session is charged to its client address: once the
    /// address's budget is spent, the next such call is refused as over it, naming the
    /// wait, not answered as unauthenticated. A valid session call from the same address
    /// is still served.
    #[tokio::test]
    async fn a_call_without_a_valid_session_is_charged_to_the_client_address() {
        within_refill(|| async {
            let trusted = ["127.0.0.1/32"];
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, Some(&trusted))),
                FailingAdapter::new(),
            )
            .await;
            // The session is opened from another address, so this one's budget is whole.
            let session = handshake(&mut served, "u", Some("203.0.113.8")).await.unwrap();
            let (client, bad) = (Some("203.0.113.9"), "not-a-session");
            let start = Instant::now();
            let first = health_from(&mut served, bad, client).await;
            let second = health_from(&mut served, bad, client).await;
            let valid = health_from(&mut served, &session, client).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                let first = first.expect_err("a call without a valid session was served");
                assert_eq!(first.code(), Code::Unauthenticated, "{first:?}");
                let second = second.expect_err("served past the limit");
                assert_eq!(retry_after_ms_of(&second).as_deref(), Some("1000"));
                assert_limited(Err::<(), _>(second), "address");
                valid.expect("a valid session call was charged to the spent address budget");
            }
            Some(elapsed)
        })
        .await;
    }

    /// A peer that is not a trusted proxy is charged as itself, whatever it forwards.
    #[tokio::test]
    async fn an_untrusted_peers_forwarded_for_is_ignored() {
        within_refill(|| async {
            let trusted = ["10.0.0.0/8"];
            let mut served = served(
                |c| c.rate_limiting = Some(limits(1, UNLIMITED, Some(&trusted))),
                FailingAdapter::new(),
            )
            .await;
            let start = Instant::now();
            handshake(&mut served, "a", Some("203.0.113.1"))
                .await
                .expect("the first handshake");
            let second = handshake(&mut served, "b", Some("203.0.113.2")).await;
            let elapsed = start.elapsed();
            if elapsed < REFILL {
                assert_limited(second, "address");
            }
            Some(elapsed)
        })
        .await;
    }
}
