use super::*;

fn relationship(cardinality: Cardinality) -> Relationship {
    Relationship {
        name: "r".to_string(),
        target_type: "T".to_string(),
        cardinality,
        foreign_key: "post_id".to_string(),
        referenced_key: "id".to_string(),
        native_join: Some(NativeJoin {
            foreign_key:    "fk_post".to_string(),
            referenced_key: "pk_post".to_string(),
            child_view:     "tv_comment".to_string(),
            parent_view:    "tv_post".to_string(),
        }),
    }
}

#[test]
fn a_list_of_children_correlates_their_foreign_key_to_the_parents_key() {
    assert_eq!(
        relationship(Cardinality::OneToMany).native_correlation(),
        Some(("fk_post", "pk_post"))
    );
}

#[test]
fn a_parent_embedded_in_its_child_correlates_its_key_to_the_childs_foreign_key() {
    for cardinality in [Cardinality::ManyToOne, Cardinality::OneToOne] {
        assert_eq!(relationship(cardinality).native_correlation(), Some(("pk_post", "fk_post")));
    }
}

#[test]
fn without_a_proof_there_is_none_and_the_schema_does_not_say_so() {
    let mut unproven = relationship(Cardinality::OneToMany);
    unproven.native_join = None;
    assert_eq!(unproven.native_correlation(), None);
    let json = serde_json::to_value(&unproven).unwrap_or_default();
    assert!(json.get("native_join").is_none(), "{json}");
}
