//! How a client proves that it knows the password (MS-NLMP, only its version 2), and the key that
//! both sides have afterwards.

use crate::status::Status;
use crate::time;
use crate::wire::{Fields, Put, Result, set, text, utf16};
use hmac::{Hmac, KeyInit, Mac};
use md4::Md4;
use md5::{Digest, Md5};
use rc4::{Rc4, StreamCipher};
use std::io::Read;
use subtle::ConstantTimeEq;

pub const SIGNATURE: &[u8; 8] = b"NTLMSSP\0";

const NEGOTIATE: u32 = 1;
const CHALLENGE: u32 = 2;
const AUTHENTICATE: u32 = 3;

const UNICODE: u32 = 1;
const REQUEST_TARGET: u32 = 1 << 2;
const SIGN: u32 = 1 << 4;
const SEAL: u32 = 1 << 5;
const NTLM: u32 = 1 << 9;
const ALWAYS_SIGN: u32 = 1 << 15;
const TARGET_IS_SERVER: u32 = 1 << 17;
const EXTENDED_SECURITY: u32 = 1 << 19;
const TARGET_INFO: u32 = 1 << 23;
const VERSION: u32 = 1 << 25;
const KEY_128: u32 = 1 << 29;
const KEY_EXCHANGE: u32 = 1 << 30;
const KEY_56: u32 = 1 << 31;

/// Facts about the server or the client, which are in the challenge and in the proof.
const END: u16 = 0;
const COMPUTER_NAME: u16 = 1;
const DOMAIN_NAME: u16 = 2;
const DNS_COMPUTER_NAME: u16 = 3;
const DNS_DOMAIN_NAME: u16 = 4;
const FLAGS: u16 = 6;
const TIMESTAMP: u16 = 7;

/// In the flags of the client: there is a checksum over all three messages.
const HAS_CHECKSUM: u32 = 2;
/// Where that checksum is in the last message.
const CHECKSUM: usize = 72;

pub type Key = [u8; 16];

pub fn random<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn hmac_md5(key: &[u8], parts: &[&[u8]]) -> Key {
    let mut mac = Hmac::<Md5>::new_from_slice(key).expect("keys of any length are fine");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn rc4(key: &Key) -> Rc4 {
    Rc4::new_from_slice(key).expect("keys of this length are fine")
}

/// Who may log in.
pub struct Account {
    user: String,
    /// All that is needed of the password.
    hash: Key,
}

impl Account {
    pub fn new(user: &str, password: &str) -> Self {
        Self {
            user: user.to_uppercase(),
            hash: Md4::digest(utf16(password)).into(),
        }
    }

    /// The key for proofs. Clients choose the domain as they like.
    pub fn proof_key(&self, domain: &str) -> Key {
        hmac_md5(&self.hash, &[&utf16(&self.user), &utf16(domain)])
    }
}

/// A login of which we have sent the challenge.
pub struct Handshake {
    negotiate: Vec<u8>,
    challenge: Vec<u8>,
    nonce: [u8; 8],
}

/// What both sides know after the login.
#[derive(Debug, PartialEq)]
pub struct Login {
    pub key: Key,
    exchanged: bool,
}

/// Who signs something with the key of a login.
#[derive(Clone, Copy)]
pub enum Side {
    Client,
    Server,
}

impl Handshake {
    pub fn new(negotiate: &[u8], server: &str, nonce: [u8; 8]) -> Result<Self> {
        let fields = Fields(negotiate);
        if fields.array(0)? != *SIGNATURE || fields.u32(8)? != NEGOTIATE {
            return Err(Status::INVALID_PARAMETER);
        }
        let wanted = fields.u32(12)?;
        let optional = SIGN | SEAL | ALWAYS_SIGN | KEY_128 | KEY_EXCHANGE | KEY_56;
        let flags = wanted & optional
            | UNICODE
            | REQUEST_TARGET
            | NTLM
            | TARGET_IS_SERVER
            | EXTENDED_SECURITY
            | TARGET_INFO
            | VERSION;

        let name = utf16(server);
        let mut info = Vec::new();
        for kind in [
            DOMAIN_NAME,
            COMPUTER_NAME,
            DNS_DOMAIN_NAME,
            DNS_COMPUTER_NAME,
        ] {
            info.u16(kind);
            info.u16(name.len() as u16);
            info.bytes(&name);
        }
        // Makes clients send the checksum.
        info.u16(TIMESTAMP);
        info.u16(8);
        info.u64(time::now());
        info.u16(END);
        info.u16(0);

        const PAYLOAD: u32 = 56;
        let mut challenge = SIGNATURE.to_vec();
        challenge.u32(CHALLENGE);
        put_place(&mut challenge, name.len(), PAYLOAD);
        challenge.u32(flags);
        challenge.bytes(&nonce);
        challenge.zeros(8);
        put_place(&mut challenge, info.len(), PAYLOAD + name.len() as u32);
        // A version of Windows, and that of this protocol.
        challenge.bytes(&[10, 0, 0, 0, 0, 0, 0, 15]);
        challenge.bytes(&name);
        challenge.bytes(&info);
        Ok(Self {
            negotiate: negotiate.to_vec(),
            challenge,
            nonce,
        })
    }

    pub fn challenge(&self) -> &[u8] {
        &self.challenge
    }

    /// Checks the client's proof. What is wrong with it stays our secret.
    pub fn finish(&self, authenticate: &[u8], account: &Account) -> Result<Login> {
        self.check(authenticate, account)
            .map_err(|_| Status::LOGON_FAILURE)
    }

    fn check(&self, authenticate: &[u8], account: &Account) -> Result<Login> {
        let fields = Fields(authenticate);
        if fields.array(0)? != *SIGNATURE || fields.u32(8)? != AUTHENTICATE {
            return Err(Status::INVALID_PARAMETER);
        }
        let place = |at| fields.part(fields.u32(at + 4)?, fields.u16(at)?.into());
        let answer = Fields(place(20)?);
        let domain = text(place(28)?).ok_or(Status::INVALID_PARAMETER)?;
        let user = text(place(36)?).ok_or(Status::INVALID_PARAMETER)?;
        let exchanged_key = place(52)?;
        let flags = fields.u32(60)?;

        let proof: Key = answer.array(0)?;
        // The old, weak kind of proof has no room for this.
        let facts = answer.0.get(16..).unwrap_or_default();
        let info = facts.get(28..).ok_or(Status::INVALID_PARAMETER)?;

        let key = account.proof_key(&domain);
        let expected = hmac_md5(&key, &[&self.nonce, facts]);
        let is_user = utf16(&user.to_uppercase()).ct_eq(&utf16(&account.user));
        if !bool::from(expected.ct_eq(&proof) & is_user) {
            return Err(Status::LOGON_FAILURE);
        }

        let mut key = hmac_md5(&key, &[&proof]);
        let exchanged = flags & KEY_EXCHANGE != 0;
        if exchanged {
            let mut sent: Key = Fields(exchanged_key).array(0)?;
            rc4(&key).apply_keystream(&mut sent);
            key = sent;
        }
        if client_flags(info)? & HAS_CHECKSUM != 0 {
            let sent: Key = fields.array(CHECKSUM)?;
            let mut message = authenticate.to_vec();
            set(&mut message, CHECKSUM, &[0; 16]);
            let expected = hmac_md5(&key, &[&self.negotiate, &self.challenge, &message]);
            if !bool::from(expected.ct_eq(&sent)) {
                return Err(Status::LOGON_FAILURE);
            }
        }
        Ok(Login { key, exchanged })
    }
}

/// Where a variable part of a message is.
fn put_place(message: &mut Vec<u8>, len: usize, offset: u32) {
    message.u16(len as u16);
    message.u16(len as u16);
    message.u32(offset);
}

/// Finds the flags among the facts in a proof.
fn client_flags(info: &[u8]) -> Result<u32> {
    let info = Fields(info);
    let mut at = 0;
    loop {
        let len = info.u16(at + 2)?;
        match info.u16(at)? {
            END => return Ok(0),
            FLAGS => return info.u32(at + 4),
            _ => at += 4 + usize::from(len),
        }
    }
}

impl Login {
    /// Signs the list of ways to log in, so that nobody can remove the better ones from it.
    pub fn sign(&self, side: Side, data: &[u8]) -> Key {
        let key = |purpose: &str| -> Key {
            let side = match side {
                Side::Client => "client-to-server",
                Side::Server => "server-to-client",
            };
            let text = format!("session key to {side} {purpose} key magic constant\0");
            Md5::new()
                .chain_update(self.key)
                .chain_update(text)
                .finalize()
                .into()
        };
        const SEQUENCE: [u8; 4] = [0; 4];
        let mut checksum = hmac_md5(&key("signing"), &[&SEQUENCE, data]);
        if self.exchanged {
            rc4(&key("sealing")).apply_keystream(&mut checksum[..8]);
        }
        let mut signature = [0; 16];
        signature[0] = 1;
        signature[4..12].copy_from_slice(&checksum[..8]);
        signature[12..].copy_from_slice(&SEQUENCE);
        signature
    }

    pub fn is_signed(&self, side: Side, data: &[u8], signature: &[u8]) -> bool {
        self.sign(side, data).ct_eq(signature).into()
    }
}

/// The client's side, for tests.
#[cfg(test)]
pub mod client {
    use super::*;

    pub fn negotiate() -> Vec<u8> {
        let mut message = SIGNATURE.to_vec();
        message.u32(NEGOTIATE);
        message.u32(UNICODE | NTLM | SIGN | ALWAYS_SIGN | EXTENDED_SECURITY | KEY_EXCHANGE);
        message.zeros(16);
        message
    }

    /// Answers a challenge.
    pub fn authenticate(
        negotiate: &[u8],
        challenge: &[u8],
        user: &str,
        password: &str,
    ) -> (Vec<u8>, Login) {
        let fields = Fields(challenge);
        let nonce: [u8; 8] = fields.array(24).unwrap();
        let info = fields
            .part(fields.u32(44).unwrap(), fields.u16(40).unwrap().into())
            .unwrap();
        let mut facts = vec![1, 1, 0, 0, 0, 0, 0, 0];
        facts.zeros(8);
        facts.bytes(&[0xaa; 8]);
        facts.zeros(4);
        facts.bytes(&info[..info.len() - 4]);
        facts.u16(FLAGS);
        facts.u16(4);
        facts.u32(HAS_CHECKSUM);
        facts.zeros(8);

        let domain = "WORKGROUP";
        let proof_key = Account::new(user, password).proof_key(domain);
        let proof = hmac_md5(&proof_key, &[&nonce, &facts]);
        let base = hmac_md5(&proof_key, &[&proof]);
        let login = Login {
            key: random().unwrap(),
            exchanged: true,
        };
        let mut sent = login.key;
        rc4(&base).apply_keystream(&mut sent);

        let answer = [&proof[..], &facts].concat();
        let mut message = SIGNATURE.to_vec();
        message.u32(AUTHENTICATE);
        let mut payload = Vec::new();
        for part in [&[][..], &answer, &utf16(domain), &utf16(user), &[], &sent] {
            put_place(&mut message, part.len(), 88 + payload.len() as u32);
            payload.bytes(part);
        }
        message.u32(UNICODE | NTLM | SIGN | ALWAYS_SIGN | EXTENDED_SECURITY | KEY_EXCHANGE);
        message.zeros(8 + 16);
        message.bytes(&payload);
        let checksum = hmac_md5(&login.key, &[negotiate, challenge, &message]);
        set(&mut message, CHECKSUM, &checksum);
        (message, login)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::example;

    /// The example in MS-NLMP, 4.2.4.
    #[test]
    fn keys_are_those_of_the_specification() {
        let account = Account::new("User", "Password");
        let key = account.proof_key("Domain");
        assert_eq!(key, *example::bytes("0c868a403bfd7a93a3001ef22ef02e3f"));

        let mut facts = vec![1, 1, 0, 0, 0, 0, 0, 0];
        facts.zeros(8);
        facts.bytes(&[0xaa; 8]);
        facts.zeros(4);
        for (kind, name) in [(DOMAIN_NAME, "Domain"), (COMPUTER_NAME, "Server")] {
            facts.u16(kind);
            facts.u16(12);
            facts.utf16(name);
        }
        facts.zeros(8);
        let nonce = example::bytes("0123456789abcdef");
        let proof = hmac_md5(&key, &[&nonce, &facts]);
        assert_eq!(proof, *example::bytes("68cd0ab851e51c96aabc927bebef6a1c"));
        let mut session = hmac_md5(&key, &[&proof]);
        assert_eq!(session, *example::bytes("8de40ccadbc14a82f15cb0ad0de95ca3"));
        let mut sent = [0x55; 16];
        rc4(&session).apply_keystream(&mut sent);
        assert_eq!(sent, *example::bytes("c5dad2544fc9799094ce1ce90bc9d03e"));
        rc4(&session).apply_keystream(&mut sent);
        session = sent;
        assert_eq!(session, [0x55; 16]);
    }

    fn example_login() -> (Handshake, Vec<u8>) {
        let handshake = Handshake {
            negotiate: example::ntlm(example::SETUP_1),
            challenge: example::ntlm(example::CHALLENGE_1),
            nonce: [0x0d, 0x1d, 0x8b, 0xa3, 0x11, 0x79, 0xd0, 0x08],
        };
        (handshake, example::ntlm(example::SETUP_2))
    }

    /// A login of Windows 8.1 at Windows 10, from Microsoft's documentation.
    #[test]
    fn a_login_of_windows_is_accepted() {
        let (handshake, authenticate) = example_login();
        let account = Account::new("Administrator", "Password01!");
        let login = handshake.finish(&authenticate, &account).unwrap();
        assert_eq!(login.key, example::SESSION_KEY);

        let ways = example::bytes("300c060a2b06010401823702020a");
        let from_client = example::bytes("0100000063775a9a5fd97f0600000000");
        let from_server = example::bytes("010000003b453cdc3524164200000000");
        assert!(login.is_signed(Side::Client, &ways, &from_client));
        assert!(!login.is_signed(Side::Client, &ways[1..], &from_client));
        assert_eq!(login.sign(Side::Server, &ways), *from_server);
    }

    #[test]
    fn wrong_proofs_are_refused() {
        let (handshake, authenticate) = example_login();
        let refused = Err(Status::LOGON_FAILURE);
        for (user, password) in [
            ("administrator", "Password01"),
            ("administrator", ""),
            ("someone", "Password01!"),
        ] {
            let account = Account::new(user, password);
            assert_eq!(handshake.finish(&authenticate, &account), refused);
        }

        let account = Account::new("administrator", "Password01!");
        for at in 0..authenticate.len() {
            let mut changed = authenticate.clone();
            changed[at] ^= 1;
            assert_eq!(
                handshake.finish(&changed, &account),
                refused,
                "byte {at} can be changed"
            );
            assert_eq!(handshake.finish(&authenticate[..at], &account), refused);
        }
    }
}
