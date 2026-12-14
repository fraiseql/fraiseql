#![allow(clippy::unwrap_used)] // Reason: test code

use super::{SecretRefRefusal as R, SecretRefScope, SecretSlot};

fn scope() -> SecretRefScope {
    SecretRefScope::new("fraiseql/tenants").unwrap()
}

#[test]
fn a_prefix_with_an_empty_or_dot_segment_is_refused() {
    for prefix in [
        "",
        "/",
        "/fraiseql",
        "fraiseql/",
        "fraiseql//tenants",
        ".",
        "fraiseql/../x",
        "a/./b",
    ] {
        let refused = SecretRefScope::new(prefix);
        assert!(refused.is_err(), "{prefix:?} was accepted");
        assert!(refused.unwrap_err().contains("secret_ref_prefix"), "{prefix:?}");
    }
}

#[test]
fn a_one_segment_prefix_is_accepted() {
    let scope = SecretRefScope::new("tenants").unwrap();
    assert_eq!(scope.slot("acme", "tenants/acme/primary"), Ok(SecretSlot::Primary));
}

#[test]
fn the_tenants_own_slot_names_its_primary_pool() {
    assert_eq!(scope().slot("acme", "fraiseql/tenants/acme/primary"), Ok(SecretSlot::Primary));
}

#[test]
fn replica_slots_carry_their_index() {
    assert_eq!(
        scope().slot("acme", "fraiseql/tenants/acme/replica/0"),
        Ok(SecretSlot::Replica(0))
    );
    assert_eq!(
        scope().slot("acme", "fraiseql/tenants/acme/replica/12"),
        Ok(SecretSlot::Replica(12))
    );
}

#[test]
fn another_tenants_slot_is_refused() {
    for reference in [
        "fraiseql/tenants/globex/primary",
        "fraiseql/tenants/acme2/primary",
        "fraiseql/tenants/acm/primary",
        "fraiseql/tenants/ACME/primary",
        "fraiseql/tenants/globex/replica/0",
        "fraiseql/tenants/globex",
    ] {
        assert_eq!(scope().slot("acme", reference), Err(R::OtherTenant), "{reference}");
    }
}

#[test]
fn a_reference_outside_the_prefix_is_refused() {
    for reference in [
        "fraiseql/database_url",
        "fraiseql/tenants2/acme/primary",
        "fraiseql/tenant/acme/primary",
        "other/tenants/acme/primary",
        "fraiseql",
        "tenants/acme/primary",
    ] {
        assert_eq!(scope().slot("acme", reference), Err(R::OutsidePrefix), "{reference}");
    }
}

#[test]
fn the_prefix_alone_is_not_a_slot() {
    assert_eq!(scope().slot("acme", "fraiseql/tenants"), Err(R::OtherTenant));
}

#[test]
fn an_empty_segment_anywhere_is_refused() {
    for reference in [
        "",
        "/fraiseql/tenants/acme/primary",
        "fraiseql//tenants/acme/primary",
        "fraiseql/tenants//acme/primary",
        "fraiseql/tenants/acme/primary/",
        "fraiseql/tenants/acme/",
        "fraiseql/tenants/acme/replica/",
        "fraiseql/tenants/acme/replica//0",
    ] {
        assert_eq!(scope().slot("acme", reference), Err(R::EmptySegment), "{reference:?}");
    }
}

#[test]
fn a_dot_segment_anywhere_is_refused() {
    for reference in [
        "fraiseql/tenants/../tenants/acme/primary",
        "fraiseql/./tenants/acme/primary",
        "fraiseql/tenants/acme/..",
        "fraiseql/tenants/acme/replica/../../globex",
        "fraiseql/tenants/acme/.",
        "../fraiseql/tenants/acme/primary",
        "fraiseql/tenants/acme/primary/..",
    ] {
        assert_eq!(scope().slot("acme", reference), Err(R::DotSegment), "{reference}");
    }
}

#[test]
fn only_primary_or_replica_and_an_index_may_follow_the_key() {
    for reference in [
        "fraiseql/tenants/acme",
        "fraiseql/tenants/acme/extra",
        "fraiseql/tenants/acme/Primary",
        "fraiseql/tenants/acme/primaries",
        "fraiseql/tenants/acme/primary/0",
        "fraiseql/tenants/acme/primary/x",
        "fraiseql/tenants/acme/primary/replica/0",
        "fraiseql/tenants/acme/replica",
        "fraiseql/tenants/acme/replicas/0",
        "fraiseql/tenants/acme/REPLICA/0",
        "fraiseql/tenants/acme/replica/0/x",
        "fraiseql/tenants/acme/replica/0/replica/1",
    ] {
        assert_eq!(scope().slot("acme", reference), Err(R::NotASlot), "{reference}");
    }
}

#[test]
fn a_replica_index_is_plain_decimal() {
    for index in [
        "-1",
        "+1",
        "01",
        "00",
        "x",
        "1x",
        " 1",
        "0x1",
        "99999999999",
        "１",
    ] {
        let reference = format!("fraiseql/tenants/acme/replica/{index}");
        assert_eq!(scope().slot("acme", &reference), Err(R::ReplicaIndex), "{reference}");
    }
}

#[test]
fn a_key_that_is_not_one_segment_names_no_slot() {
    for key in ["", "acme/replica", "..", "."] {
        let reference = format!("fraiseql/tenants/{key}/primary");
        assert!(scope().slot(key, &reference).is_err(), "{key:?} named {reference:?}");
    }
}

#[test]
fn every_refusal_reads_as_a_reason() {
    for refusal in [
        R::EmptySegment,
        R::DotSegment,
        R::OutsidePrefix,
        R::OtherTenant,
        R::NotASlot,
        R::ReplicaIndex,
    ] {
        assert!(!refusal.to_string().is_empty(), "{refusal:?}");
    }
}
