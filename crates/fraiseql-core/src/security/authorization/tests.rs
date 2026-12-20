//! [`authorization_bytes`] against each form an `Authorization` value takes.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use http::HeaderValue;

use super::{Authorization, Malformed, authorization_bytes};

const NOT_BEARER: Authorization<'static> = Authorization::Malformed(Malformed::NotBearer);
const NOT_VISIBLE: Authorization<'static> = Authorization::Malformed(Malformed::NotVisibleAscii);

#[test]
fn no_value_is_absent() {
    assert_eq!(authorization_bytes(None), Authorization::Absent);
}

/// Each form a header value can hold.
#[test]
fn each_form_a_header_can_hold() {
    let cases: [(&[u8], Authorization<'static>); 13] = [
        (b"Bearer abc.def", Authorization::Bearer("abc.def")),
        (b"Bearer  abc.def \t", Authorization::Bearer("abc.def")),
        (b"Bearer a\tb", Authorization::Bearer("a\tb")),
        (b"Basic dXNlcjpwYXNz", NOT_BEARER),
        (b"bearer abc", NOT_BEARER),
        (b"Bearer\tabc", NOT_BEARER),
        (b"Bearer ", NOT_BEARER),
        (b"", NOT_BEARER),
        (b"abc", NOT_BEARER),
        (b"Bearer t\xf6ken", NOT_VISIBLE),
        (b"Bearer t\xc3\xa9", NOT_VISIBLE),
        (b"Bearer \xff", NOT_VISIBLE),
        (b"\x80", NOT_VISIBLE),
    ];
    for (bytes, expected) in cases {
        assert!(HeaderValue::from_bytes(bytes).is_ok(), "a header can hold {bytes:?}");
        assert_eq!(authorization_bytes(Some(bytes)), expected, "{bytes:?}");
    }
}

/// Bytes no header value can hold are not visible ASCII: a control byte, a line break, DEL,
/// and invalid UTF-8.
#[test]
fn bytes_no_header_can_hold_are_not_visible_ascii() {
    for bytes in [
        &b"Bearer abc\x01def"[..],
        b"Bearer abc\r\n",
        b"Bearer abc\n",
        b"Bearer abc\x7f",
        b"Bearer \x00",
        b"Bearer \xff\xfe",
    ] {
        assert_eq!(authorization_bytes(Some(bytes)), NOT_VISIBLE, "{bytes:?}");
    }
}

/// Byte by byte, a credential reads as a bearer credential exactly when the byte is visible
/// ASCII or a horizontal tab, which is exactly when a header value holding it reads as text.
#[test]
fn a_byte_is_read_when_and_only_when_it_is_visible_ascii_or_a_tab() {
    for byte in 0..=u8::MAX {
        let bytes = [b"Bearer a".as_slice(), &[byte], b"z"].concat();
        let visible = byte == b'\t' || (0x20..0x7f).contains(&byte);
        let as_text = HeaderValue::from_bytes(&bytes).is_ok_and(|value| value.to_str().is_ok());
        assert_eq!(as_text, visible, "{byte:#04x}: a header value reads as text");
        let read = authorization_bytes(Some(&bytes));
        assert_eq!(matches!(read, Authorization::Bearer(_)), visible, "{byte:#04x}: {read:?}");
        assert_eq!(read == NOT_VISIBLE, !visible, "{byte:#04x}: {read:?}");
    }
}
