//! `ListFlights` on the server's Flight service lists exactly the `flight_views` it serves:
//! none of the library's demo views, which the server clears, and every declared view it
//! registered.

use fraiseql_arrow::{
    FlightTicket,
    arrow_flight::{Criteria, flight_service_server::FlightService as _},
};
use futures::StreamExt as _;

use super::{adapter, authorized, server_service};

async fn listed(service: &fraiseql_arrow::FraiseQLFlightService) -> Vec<String> {
    let mut stream = service
        .list_flights(authorized(Criteria {
            expression: vec![].into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut names = Vec::new();
    while let Some(info) = stream.next().await {
        for path in info.unwrap().flight_descriptor.unwrap().path {
            match FlightTicket::decode(path.as_bytes()).unwrap() {
                FlightTicket::OptimizedView { view, .. } => names.push(view),
                other => panic!("not a view's ticket: {other:?}"),
            }
        }
    }
    names
}

#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn list_flights_lists_exactly_the_declared_views() {
    let pg = adapter().await;
    let service = server_service(&pg, &[]).await;
    assert!(listed(&service).await.is_empty(), "nothing is declared, so nothing is listed");

    let service = server_service(&pg, &["p_flight_dec_v", "p_flight_dec_nan"]).await;
    assert_eq!(listed(&service).await, ["p_flight_dec_nan", "p_flight_dec_v"]);
}
