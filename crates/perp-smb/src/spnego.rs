//! The wrapping around logins (MS-SPNG), in which both sides agree on a way to log in. We only
//! offer NTLM. Some clients send that without the wrapping.

use crate::ntlm;
use crate::status::Status;
use crate::wire::Result;

const SPNEGO: &[u8] = b"\x2b\x06\x01\x05\x05\x02";
const NTLM: &[u8] = b"\x2b\x06\x01\x04\x01\x82\x37\x02\x02\x0a";

const OCTETS: u8 = 0x04;
const OBJECT: u8 = 0x06;
const ENUMERATED: u8 = 0x0a;
const SEQUENCE: u8 = 0x30;
const FIRST_TOKEN: u8 = 0x60;
const LATER_TOKEN: u8 = 0xa1;

const fn field(number: u8) -> u8 {
    0xa0 + number
}

/// What a client sent.
#[derive(Default, Debug, PartialEq)]
pub struct Token<'a> {
    /// The ways to log in that the client knows, as it sent them.
    pub ways: Option<&'a [u8]>,
    /// A message of the way that the client prefers.
    pub message: Option<&'a [u8]>,
    /// Signature of the ways to log in.
    pub signature: Option<&'a [u8]>,
    pub is_wrapped: bool,
}

/// How far the login is.
#[derive(Clone, Copy)]
pub enum Progress {
    Complete = 0,
    Incomplete = 1,
}

/// Takes the next element, which has to be a `tag`.
fn take<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let (&[found, short], mut rest) = input.split_first_chunk()?;
    if found != tag {
        return None;
    }
    let mut len = usize::from(short);
    if short >= 0x80 {
        let count = usize::from(short & 0x7f);
        let (bytes, after) = rest.split_at_checked(count).filter(|_| count <= 3)?;
        len = bytes.iter().fold(0, |len, byte| len << 8 | *byte as usize);
        rest = after;
    }
    let (content, rest) = rest.split_at_checked(len)?;
    *input = rest;
    Some(content)
}

pub fn parse(blob: &[u8]) -> Result<Token<'_>> {
    if blob.starts_with(ntlm::SIGNATURE) {
        return Ok(Token {
            message: Some(blob),
            ..Token::default()
        });
    }
    unwrap(blob).ok_or(Status::INVALID_PARAMETER)
}

fn unwrap(mut blob: &[u8]) -> Option<Token<'_>> {
    let mut token = Token {
        is_wrapped: true,
        ..Token::default()
    };
    let is_first = blob.first() == Some(&FIRST_TOKEN);
    let mut fields = if is_first {
        let mut content = take(&mut blob, FIRST_TOKEN)?;
        if take(&mut content, OBJECT)? != SPNEGO {
            return None;
        }
        take(&mut content, field(0))?
    } else {
        take(&mut blob, LATER_TOKEN)?
    };
    let mut fields = take(&mut fields, SEQUENCE)?;
    while let Some(tag) = fields.first().copied() {
        let mut content = take(&mut fields, tag)?;
        if tag == field(0) && is_first {
            token.ways = Some(content);
        } else if tag == field(2) {
            token.message = Some(take(&mut content, OCTETS)?);
        } else if tag == field(3) {
            token.signature = Some(take(&mut content, OCTETS)?);
        }
    }
    Some(token)
}

fn wrap(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    let mut element = vec![tag];
    match len {
        0..0x80 => element.push(len as u8),
        0x80..0x100 => element.extend([0x81, len as u8]),
        _ => element.extend([0x82, (len >> 8) as u8, len as u8]),
    }
    element.extend(parts.iter().copied().flatten());
    element
}

/// Tells clients at the very beginning how to log in.
pub fn offer() -> Vec<u8> {
    let ways = wrap(SEQUENCE, &[&wrap(OBJECT, &[NTLM])]);
    let token = wrap(SEQUENCE, &[&wrap(field(0), &[&ways])]);
    wrap(
        FIRST_TOKEN,
        &[&wrap(OBJECT, &[SPNEGO]), &wrap(field(0), &[&token])],
    )
}

/// An answer to a client's token.
pub fn answer(progress: Progress, message: Option<&[u8]>, signature: Option<&[u8]>) -> Vec<u8> {
    let octets = |number, bytes| wrap(field(number), &[&wrap(OCTETS, &[bytes])]);
    let mut fields = wrap(field(0), &[&wrap(ENUMERATED, &[&[progress as u8]])]);
    if matches!(progress, Progress::Incomplete) {
        fields.extend(wrap(field(1), &[&wrap(OBJECT, &[NTLM])]));
    }
    fields.extend(message.into_iter().flat_map(|message| octets(2, message)));
    fields.extend(signature.into_iter().flat_map(|bytes| octets(3, bytes)));
    wrap(LATER_TOKEN, &[&wrap(SEQUENCE, &[&fields])])
}

/// The client's side, for tests.
#[cfg(test)]
pub mod client {
    use super::*;

    pub const WAYS: &[u8] = b"\x30\x0c\x06\x0a\x2b\x06\x01\x04\x01\x82\x37\x02\x02\x0a";

    pub fn first(message: &[u8]) -> Vec<u8> {
        let fields = [
            wrap(field(0), &[WAYS]),
            wrap(field(2), &[&wrap(OCTETS, &[message])]),
        ];
        let token = wrap(SEQUENCE, &[&fields.concat()]);
        wrap(
            FIRST_TOKEN,
            &[&wrap(OBJECT, &[SPNEGO]), &wrap(field(0), &[&token])],
        )
    }

    pub fn later(message: &[u8], signature: &[u8]) -> Vec<u8> {
        let fields = [
            wrap(field(2), &[&wrap(OCTETS, &[message])]),
            wrap(field(3), &[&wrap(OCTETS, &[signature])]),
        ];
        wrap(LATER_TOKEN, &[&wrap(SEQUENCE, &[&fields.concat()])])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::example;

    #[test]
    fn tokens_are_those_of_windows() {
        let blob = example::blob(example::SETUP_1);
        let token = parse(&blob).unwrap();
        assert_eq!(token.ways, Some(client::WAYS));
        assert!(token.message.unwrap().starts_with(ntlm::SIGNATURE));
        assert_eq!(client::first(token.message.unwrap()), blob);

        let blob = example::blob(example::CHALLENGE_1);
        let token = parse(&blob).unwrap();
        assert_eq!(answer(Progress::Incomplete, token.message, None), blob);

        let blob = example::blob(example::DONE);
        let token = parse(&blob).unwrap();
        assert_eq!(answer(Progress::Complete, None, token.signature), blob);

        let blob = example::blob(example::SETUP_2);
        let token = parse(&blob).unwrap();
        assert!(token.message.is_some() && token.signature.is_some());
    }

    #[test]
    fn broken_tokens_are_refused() {
        let blob = example::blob(example::SETUP_2);
        for len in 0..blob.len() {
            assert!(parse(&blob[..len]).is_err());
        }
        assert!(parse(b"\xa1\x84\xff\xff\xff\xff").is_err());
        assert!(parse(b"\xa1\xff").is_err());
        let raw = parse(b"NTLMSSP\0...").unwrap();
        assert!(!raw.is_wrapped && raw.message.is_some());
    }

    #[test]
    fn the_offer_can_be_read() {
        assert_eq!(parse(&offer()).unwrap().ways, Some(client::WAYS));
    }
}
