#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use fraiseql_core::{security::SecurityContext, types::UserId};

use super::{Reidentified, StreamRefusal, settle};

fn principal(user: &str, roles: &[&str]) -> SecurityContext {
    let mut ctx = SecurityContext::system_job("t", "r", vec![], vec![], None);
    ctx.user_id = UserId::new(user);
    ctx.roles = roles.iter().map(ToString::to_string).collect();
    ctx
}

#[test]
fn a_principal_identified_again_replaces_the_one_held() {
    let mut held = Some(principal("u", &["auditor"]));
    settle(&mut held, Reidentified::As(Some(Box::new(principal("u", &["viewer"]))))).unwrap();
    assert_eq!(held.unwrap().roles, vec!["viewer".to_string()]);
}

#[test]
fn a_principal_identified_as_no_one_ends_the_response() {
    let mut held = Some(principal("u", &["auditor"]));
    let refused = settle(&mut held, Reidentified::As(None));
    assert!(matches!(refused, Err(StreamRefusal::Forbidden(_))), "{refused:?}");
}

#[test]
fn an_anonymous_response_identified_as_no_one_goes_on_anonymous() {
    let mut held = None;
    settle(&mut held, Reidentified::As(None)).unwrap();
    assert!(held.is_none());
}

#[test]
fn a_principal_nothing_identifies_again_is_kept() {
    let mut held = Some(principal("u", &["auditor"]));
    settle(&mut held, Reidentified::NotReidentified).unwrap();
    assert_eq!(held.unwrap().roles, vec!["auditor".to_string()]);
}
