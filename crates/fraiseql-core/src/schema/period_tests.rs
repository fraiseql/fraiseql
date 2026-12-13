use super::is_zone_spelling;

#[test]
fn a_zone_name_is_spelled_with_letters_digits_and_four_marks() {
    for zone in [
        "UTC",
        "America/Argentina/Buenos_Aires",
        "Etc/GMT+5",
        "Etc/GMT-14",
    ] {
        assert!(is_zone_spelling(zone), "{zone}");
    }
}

#[test]
fn anything_else_is_not_a_zone_name() {
    for zone in [
        "",
        "UTC'",
        "Europe/../UTC",
        "Europe/Paris ",
        "Europe\\Paris",
        "Zoné",
    ] {
        assert!(!is_zone_spelling(zone), "{zone:?}");
    }
}
