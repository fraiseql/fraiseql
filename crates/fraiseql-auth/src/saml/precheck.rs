//! A refuse-only check on the raw `SAMLResponse`, before its signature is verified.
//!
//! Verification is expensive and runs in the system's libxml2 and xmlsec1: the document
//! is parsed, canonicalized, its signature checked and the tree reduced to the signed
//! bytes. A response that the checks after it would refuse for being expired, replayed,
//! or shaped as no IdP sends one need not reach it. This module reads the document with
//! a pure-Rust parser and refuses those, so a response captured once cannot be re-posted
//! to make the server repeat that work for it.
//!
//! # Why reading unsigned bytes is sound here
//!
//! Nothing read here is ever used to **accept**: the module can only refuse, and every
//! value the login uses still comes out of the verified, reduced document. What makes the
//! refusals meaningful is the structure rule: a response carries exactly one assertion,
//! so the times and the ID read here are those of the one element the signature has to
//! cover. Editing them to look fresh breaks that signature.
//!
//! # What it refuses
//!
//! 1. **Shape.** The root is a SAML protocol `Response`, holding exactly one `Assertion` or
//!    `EncryptedAssertion` as a direct child, and the `Response` and the `Assertion` each carry at
//!    most one XML Signature as a direct child. A response with several assertions is refused: the
//!    login consumes one, and several are the shape of an XML-signature-wrapping attempt, where the
//!    signed element is not the one a reader meets first. A document this parser cannot read is
//!    refused too, so a second reading of the document cannot differ from the one checked here.
//! 2. **Times**, with the service provider's own `max_issue_delay` and `max_clock_skew`: a
//!    `Response` or `Assertion` `IssueInstant` too old, an assertion `Conditions` `NotOnOrAfter`
//!    past, or every bearer `SubjectConfirmationData` `NotOnOrAfter` past (samael accepts an
//!    assertion when any one bearer confirmation holds). Each is a refusal samael itself makes on
//!    the same document; this changes which step refuses, not what is accepted. A time that does
//!    not parse is left to samael.
//! 3. **Replay.** A plaintext assertion `ID` already recorded in the replay store. Recording still
//!    happens only after verification.
//!
//! An `EncryptedAssertion` carries its `ID` and conditions inside the ciphertext, so for
//! it only the shape and the `Response` `IssueInstant` are checked.

use fraiseql_time::{Timestamp, jiff::SignedDuration};
use quick_xml::{
    XmlVersion,
    events::{BytesStart, Event},
    name::{Namespace, ResolveResult},
    reader::NsReader,
};

use super::{SamlError, replay::SamlReplayStore};

/// The SAML 2.0 protocol namespace (`samlp:`).
const PROTOCOL_NS: &[u8] = b"urn:oasis:names:tc:SAML:2.0:protocol";
/// The SAML 2.0 assertion namespace (`saml:`).
const ASSERTION_NS: &[u8] = b"urn:oasis:names:tc:SAML:2.0:assertion";
/// The XML Signature namespace (`ds:`).
const DSIG_NS: &[u8] = b"http://www.w3.org/2000/09/xmldsig#";
/// The bearer subject-confirmation method, the one samael validates.
const BEARER: &str = "urn:oasis:names:tc:SAML:2.0:cm:bearer";

/// The prefix of every refusal this module makes.
pub(super) const REFUSAL: &str = "refused before signature verification";

/// The service provider's time bounds, as samael applies them.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bounds {
    /// How long after its `IssueInstant` a response or assertion is accepted.
    pub(super) max_issue_delay: SignedDuration,
    /// The tolerance applied to every `NotOnOrAfter`.
    pub(super) max_clock_skew:  SignedDuration,
}

/// Refuse a response that verification would refuse for its shape, its times or a
/// replayed assertion `ID`, without verifying it.
///
/// # Errors
///
/// [`SamlError::Verification`] for the shape and the times, [`SamlError::Replay`] for a
/// recorded assertion `ID`, and whatever the replay store's lookup fails with.
pub(super) async fn precheck(
    xml: &str,
    bounds: Bounds,
    replay: &dyn SamlReplayStore,
    now: Timestamp,
) -> Result<(), SamlError> {
    if let Some(id) = check_document(xml, bounds, now)? {
        if replay.contains(&id, now).await? {
            return Err(SamlError::Replay);
        }
    }
    Ok(())
}

/// The shape and time checks. Returns the plaintext assertion `ID`, when there is one.
///
/// # Errors
///
/// [`SamlError::Verification`] naming the rule the document breaks.
pub(super) fn check_document(
    xml: &str,
    bounds: Bounds,
    now: Timestamp,
) -> Result<Option<String>, SamlError> {
    let scan = Scan::read(xml)?;
    // Past the last instant a `Timestamp` holds, a bound has not run out.
    let ended =
        |at: Timestamp, bound: SignedDuration| at.checked_add(bound).is_some_and(|end| end < now);
    let too_old =
        |instant: Option<Timestamp>| instant.is_some_and(|at| ended(at, bounds.max_issue_delay));
    let past = |at: Timestamp| ended(at, bounds.max_clock_skew);

    if too_old(scan.response_issue_instant) {
        return Err(refuse("the response's IssueInstant is too old"));
    }
    if too_old(scan.assertion_issue_instant) {
        return Err(refuse("the assertion's IssueInstant is too old"));
    }
    if scan.conditions_not_on_or_after.is_some_and(past) {
        return Err(refuse("the assertion's Conditions NotOnOrAfter has passed"));
    }
    let bearers = &scan.bearer_not_on_or_after;
    if !bearers.is_empty() && bearers.iter().all(|at| at.is_some_and(past)) {
        return Err(refuse("every bearer SubjectConfirmationData NotOnOrAfter has passed"));
    }
    Ok(scan.assertion_id)
}

fn refuse(reason: &str) -> SamlError {
    SamlError::Verification(format!("{REFUSAL}: {reason}"))
}

/// What one element on the open-element stack is, as far as these rules care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    Response,
    Assertion,
    EncryptedAssertion,
    Subject,
    /// A `SubjectConfirmation`; `true` when its method is bearer.
    Confirmation(bool),
    Other,
}

/// What the document says, read once.
#[derive(Debug, Default)]
struct Scan {
    response_issue_instant:     Option<Timestamp>,
    assertion_issue_instant:    Option<Timestamp>,
    assertion_id:               Option<String>,
    conditions_not_on_or_after: Option<Timestamp>,
    /// One entry per bearer `SubjectConfirmation`: its data's `NotOnOrAfter`, `None` when
    /// it has none (samael refuses that confirmation, so it never expires one here).
    bearer_not_on_or_after:     Vec<Option<Timestamp>>,
    assertions:                 usize,
    response_signatures:        usize,
    assertion_signatures:       usize,
}

impl Scan {
    fn read(xml: &str) -> Result<Self, SamlError> {
        let mut reader = NsReader::from_str(xml);
        reader.config_mut().expand_empty_elements = true;
        let mut scan = Self::default();
        let mut stack: Vec<Open> = Vec::new();

        loop {
            let (namespace, event) = reader
                .read_resolved_event()
                .map_err(|_| refuse("the document is not well-formed XML"))?;
            match event {
                Event::Start(element) => {
                    let open = scan.open(&namespace, &element, &stack)?;
                    stack.push(open);
                },
                Event::End(_) => {
                    stack.pop();
                },
                // quick-xml ends a document with elements still open without an error.
                Event::Eof if stack.is_empty() => break,
                Event::Eof => return Err(refuse("the document is not well-formed XML")),
                _ => {},
            }
        }

        if scan.assertions != 1 {
            return Err(refuse("a response must carry exactly one assertion"));
        }
        Ok(scan)
    }

    /// Classify an opening element and record what the rules need from it.
    fn open(
        &mut self,
        namespace: &ResolveResult<'_>,
        element: &BytesStart<'_>,
        stack: &[Open],
    ) -> Result<Open, SamlError> {
        let local = element.local_name();
        let in_ns = |ns: &[u8]| matches!(namespace, ResolveResult::Bound(Namespace(n)) if *n == ns);
        let parent = stack.last().copied();

        if stack.is_empty() {
            if !(in_ns(PROTOCOL_NS) && local.as_ref() == b"Response") {
                return Err(refuse("the root element is not a SAML protocol Response"));
            }
            self.response_issue_instant = instant(attribute(element, b"IssueInstant")?);
            return Ok(Open::Response);
        }

        if in_ns(ASSERTION_NS) && matches!(local.as_ref(), b"Assertion" | b"EncryptedAssertion") {
            self.assertions += 1;
            if self.assertions > 1 {
                return Err(refuse("a response must carry exactly one assertion"));
            }
            if parent != Some(Open::Response) {
                return Err(refuse("the assertion is not a direct child of the Response"));
            }
            if local.as_ref() == b"EncryptedAssertion" {
                return Ok(Open::EncryptedAssertion);
            }
            self.assertion_id = attribute(element, b"ID")?;
            self.assertion_issue_instant = instant(attribute(element, b"IssueInstant")?);
            return Ok(Open::Assertion);
        }

        if in_ns(DSIG_NS) && local.as_ref() == b"Signature" {
            let count = match parent {
                Some(Open::Response) => Some(&mut self.response_signatures),
                Some(Open::Assertion) => Some(&mut self.assertion_signatures),
                _ => None,
            };
            if let Some(count) = count {
                *count += 1;
                if *count > 1 {
                    return Err(refuse("an element carries more than one signature"));
                }
            }
            return Ok(Open::Other);
        }

        if !in_ns(ASSERTION_NS) {
            return Ok(Open::Other);
        }
        Ok(match (parent, local.as_ref()) {
            (Some(Open::Assertion), b"Conditions") => {
                self.conditions_not_on_or_after = instant(attribute(element, b"NotOnOrAfter")?);
                Open::Other
            },
            (Some(Open::Assertion), b"Subject") => Open::Subject,
            (Some(Open::Subject), b"SubjectConfirmation") => {
                let bearer = attribute(element, b"Method")?.as_deref() == Some(BEARER);
                if bearer {
                    self.bearer_not_on_or_after.push(None);
                }
                Open::Confirmation(bearer)
            },
            (Some(Open::Confirmation(true)), b"SubjectConfirmationData") => {
                if let Some(last) = self.bearer_not_on_or_after.last_mut() {
                    *last = instant(attribute(element, b"NotOnOrAfter")?);
                }
                Open::Other
            },
            _ => Open::Other,
        })
    }
}

/// An unprefixed attribute's value, normalized as XML 1.0 normalizes it, as libxml2 does.
fn attribute(element: &BytesStart<'_>, name: &[u8]) -> Result<Option<String>, SamlError> {
    for attr in element.attributes() {
        let attr = attr.map_err(|_| refuse("the document is not well-formed XML"))?;
        if attr.key.as_ref() == name {
            let value = attr
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|_| refuse("the document is not well-formed XML"))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

/// An `xs:dateTime`, or `None` when it does not parse (samael then refuses it itself).
fn instant(value: Option<String>) -> Option<Timestamp> {
    value.and_then(|v| Timestamp::parse_rfc3339_strict(v.trim()).ok())
}

#[cfg(test)]
mod tests;
