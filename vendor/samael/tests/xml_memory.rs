//! Reducing a response to its signed element frees what it detaches, and nothing it still
//! reads.
//!
//! libxml2 lets a process install its own allocator (`xmlMemSetup`), and xmlsec allocates
//! through it too, so counting the blocks it hands out and takes back measures every
//! allocation either library makes on behalf of a reduction. This test is the only one in
//! its binary: the allocator is process-wide and must be installed before libxml2 is used.
//!
//! Both signing shapes are reduced. A response signed on its assertion alone makes the
//! reduction move the assertion to the document root and drop the old root; one signed on
//! the response prunes unsigned nodes in place. The assertion-signed shape is reduced twice:
//! with its prefix declared on the assertion, and declared only on the response, where the
//! moved assertion points into the tree being dropped. Every node either step detaches is out of
//! `xmlFreeDoc`'s reach, so each must be freed by its wrapper, and the moved assertion must
//! no longer point into the tree that is freed. glibc's `M_PERTURB` fills freed memory with
//! a fixed byte, so a read of a freed namespace shows in the output instead of passing by
//! chance.

use std::{
    ffi::{c_char, c_void},
    sync::atomic::{AtomicIsize, Ordering},
};

use chrono::{Duration, Utc};
use samael::{
    crypto::{CertificateDer, Crypto, CryptoProvider as _, ReduceMode},
    idp::{
        CertificateParams, IdentityProvider, KeyType, Rsa,
        response_builder::build_response_template,
    },
    signature::Signature,
    traits::ToXml as _,
};

/// Blocks handed out by the counting allocator and not yet freed.
static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe extern "C" fn counting_malloc(size: usize) -> *mut c_void {
    // SAFETY: plain libc malloc; libxml2 frees the block through `counting_free`.
    let block = unsafe { libc::malloc(size) };
    if !block.is_null() {
        LIVE.fetch_add(1, Ordering::Relaxed);
    }
    block
}

unsafe extern "C" fn counting_free(block: *mut c_void) {
    if !block.is_null() {
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
    // SAFETY: every block libxml2 frees came from libc malloc, through this allocator or the
    // default one, which is libc's too.
    unsafe { libc::free(block) }
}

unsafe extern "C" fn counting_realloc(block: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: libc realloc on a block libc allocated.
    let moved = unsafe { libc::realloc(block, size) };
    if block.is_null() && !moved.is_null() {
        LIVE.fetch_add(1, Ordering::Relaxed);
    }
    moved
}

unsafe extern "C" fn counting_strdup(text: *const c_char) -> *mut c_char {
    // SAFETY: libxml2 passes a NUL-terminated string; the copy is that length plus the NUL.
    unsafe {
        let len = libc::strlen(text) + 1;
        let copy = counting_malloc(len).cast::<c_char>();
        if !copy.is_null() {
            std::ptr::copy_nonoverlapping(text, copy, len);
        }
        copy
    }
}

/// Which element carries the signature.
#[derive(Clone, Copy, Debug)]
enum Signed {
    Assertion,
    /// The assertion is signed, and its prefix is declared only on the `Response`, as many
    /// IdPs send it: the moved assertion's namespace references point into the old root.
    AssertionPrefixOnResponse,
    Response,
}

const ASSERTION_NS: &str = r#"xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion""#;

/// A signed response and the certificate that verifies it.
fn signed_response(idp: &IdentityProvider, cert: &CertificateDer, signed: Signed) -> String {
    let mut response = build_response_template(
        cert,
        "user@example.com",
        "https://sp.example.com/metadata",
        "https://idp.example.com",
        "https://sp.example.com/acs",
        "id-request-1",
        &[],
    );
    let assertion = response.assertion.as_mut().expect("an assertion");
    match signed {
        Signed::Assertion | Signed::AssertionPrefixOnResponse => {
            assertion.signature = Some(Signature::template(&assertion.id, cert));
            response.signature = None;
        },
        Signed::Response => assertion.signature = None,
    }
    if let Some(data) = response
        .assertion
        .as_mut()
        .and_then(|a| a.subject.as_mut())
        .and_then(|s| s.subject_confirmations.as_mut())
        .and_then(|c| c.first_mut())
        .and_then(|c| c.subject_confirmation_data.as_mut())
    {
        data.not_on_or_after = Some(Utc::now() + Duration::minutes(5));
    }
    let xml = response.to_string().expect("serialize");
    let signed_xml =
        Crypto::sign_xml(xml, &idp.export_private_key_der().expect("key der")).expect("sign");
    if !matches!(signed, Signed::AssertionPrefixOnResponse) {
        return signed_xml;
    }
    // Exclusive canonicalization renders a prefix on the element that uses it, wherever it
    // is declared, so moving every declaration to the root leaves the signature valid.
    let undeclared = signed_xml.replace(&format!(" {ASSERTION_NS}"), "");
    let root =
        undeclared.find("<saml2p:Response").expect("a Response root") + "<saml2p:Response".len();
    let moved = format!("{} {ASSERTION_NS}{}", &undeclared[..root], &undeclared[root..]);
    assert_eq!(moved.matches(ASSERTION_NS).count(), 1, "one declaration, on the root");
    moved
}

/// Reduce `xml` `calls` times, check each result, and return the live libxml2 blocks after.
fn live_after(calls: usize, xml: &str, cert: &CertificateDer, signed: Signed) -> isize {
    for _ in 0..calls {
        let reduced =
            Crypto::reduce_xml_to_signed(xml, std::slice::from_ref(cert), ReduceMode::default())
                .expect("the response reduces");
        assert!(
            reduced.contains("<saml2:Assertion ")
                && reduced.contains("<saml2:NameID")
                && reduced.contains("user@example.com</saml2:NameID>")
                && reduced.contains(ASSERTION_NS),
            "a {signed:?}-signed response reduced to {reduced}"
        );
        if !matches!(signed, Signed::Response) {
            assert!(
                !reduced.contains("<saml2p:Response"),
                "the assertion is the reduced document's root: {reduced}"
            );
        }
    }
    LIVE.load(Ordering::Relaxed)
}

#[test]
fn a_reduction_frees_what_it_detaches_and_reads_nothing_freed() {
    // SAFETY: mallopt only sets glibc's allocator options; set before anything is allocated
    // that a later read could depend on.
    assert_eq!(unsafe { libc::mallopt(libc::M_PERTURB, 0xA5) }, 1, "mallopt(M_PERTURB)");
    // SAFETY: installed before this binary touches libxml2; the four functions keep libxml2's
    // contracts (malloc/free/realloc/strdup over libc's allocator).
    let installed = unsafe {
        libxml::bindings::xmlMemSetup(
            Some(counting_free),
            Some(counting_malloc),
            Some(counting_realloc),
            Some(counting_strdup),
        )
    };
    assert_eq!(installed, 0, "xmlMemSetup refused the counting allocator");

    let idp = IdentityProvider::generate_new(KeyType::Rsa(Rsa::Rsa2048)).expect("key");
    let cert = idp
        .create_certificate(&CertificateParams {
            common_name:           "https://idp.example.com",
            issuer_name:           "https://idp.example.com",
            days_until_expiration: 3650,
        })
        .expect("certificate");

    for signed in [
        Signed::Assertion,
        Signed::AssertionPrefixOnResponse,
        Signed::Response,
    ] {
        let xml = signed_response(&idp, &cert, signed);
        // libxml2 and xmlsec set up global state on first use; measure past it.
        let warm = live_after(3, &xml, &cert, signed);
        let after_20 = live_after(20, &xml, &cert, signed);
        let after_40 = live_after(20, &xml, &cert, signed);
        assert!(warm > 0, "the counting allocator saw no libxml2 block");
        assert_eq!(
            (after_20 - warm, after_40 - after_20),
            (0, 0),
            "live libxml2 blocks grew across {signed:?}-signed reductions (after warm-up \
             {warm}, then {after_20}, then {after_40})"
        );
    }
}
