//! Signatures under messages, without which nobody can take part (MS-SMB2, 3.1.4).

use crate::wire::{FROM_SERVER, HEADER, SIGNED, set};
use aes::Aes128;
use aes_gcm::Aes128Gcm;
use aes_gcm::aead::AeadInOut;
use cmac::Cmac;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;

const SIGNATURE: std::ops::Range<usize> = 48..HEADER;

/// A running hash of all that was said before the login, from which the key is made. So nobody can
/// have changed any of it.
pub type Preauth = [u8; 64];

pub fn extend(hash: &mut Preauth, message: &[u8]) {
    *hash = Sha512::new()
        .chain_update(*hash)
        .chain_update(message)
        .finalize()
        .into();
}

/// The ways to sign, with their numbers in the protocol.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Algorithm {
    HmacSha256 = 0,
    AesCmac = 1,
    /// By far the fastest.
    AesGmac = 2,
}

/// Signs and checks the messages of one session.
pub enum Signer {
    HmacSha256(Hmac<Sha256>),
    AesCmac(Cmac<Aes128>),
    AesGmac(Aes128Gcm),
}

/// Makes a key for one purpose out of the key of the login (SP 800-108, in counter mode).
fn derive(key: &[u8; 16], label: &[u8], context: &[u8]) -> [u8; 16] {
    let mut mac = hmac_sha256(key);
    mac.update(&1u32.to_be_bytes());
    mac.update(label);
    mac.update(&[0]);
    mac.update(context);
    mac.update(&128u32.to_be_bytes());
    let mut derived = [0; 16];
    derived.copy_from_slice(&mac.finalize().into_bytes()[..16]);
    derived
}

fn hmac_sha256(key: &[u8]) -> Hmac<Sha256> {
    Hmac::new_from_slice(key).expect("keys of any length are fine")
}

impl Signer {
    pub fn new(dialect: u16, algorithm: Algorithm, key: &[u8; 16], preauth: &Preauth) -> Self {
        let key = match dialect {
            ..0x300 => *key,
            0x300..0x311 => derive(key, b"SMB2AESCMAC\0", b"SmbSign\0"),
            _ => derive(key, b"SMBSigningKey\0", preauth),
        };
        match algorithm {
            Algorithm::HmacSha256 => Self::HmacSha256(hmac_sha256(&key)),
            Algorithm::AesCmac => Self::AesCmac(Cmac::new(&key.into())),
            Algorithm::AesGmac => Self::AesGmac(Aes128Gcm::new(&key.into())),
        }
    }

    /// The signature of `message`, whose field for it is empty.
    fn signature(&self, message: &[u8]) -> [u8; 16] {
        let mut signature = [0; 16];
        match self {
            Self::HmacSha256(mac) => {
                let hash = mac.clone().chain_update(message).finalize().into_bytes();
                signature.copy_from_slice(&hash[..16]);
            }
            Self::AesCmac(mac) => {
                let hash = mac.clone().chain_update(message).finalize().into_bytes();
                signature.copy_from_slice(&hash);
            }
            Self::AesGmac(cipher) => {
                let tag = cipher
                    .encrypt_inout_detached(&nonce(message).into(), message, (&mut [][..]).into())
                    .expect("messages are never too long");
                signature.copy_from_slice(&tag);
            }
        }
        signature
    }

    /// Whether both parts of an answer can be signed. They have the same number, and AES-GMAC gives
    /// its key away if it is used twice with one. Clients do not look at the first signature.
    pub fn can_sign_twice(&self) -> bool {
        !matches!(self, Self::AesGmac(_))
    }

    pub fn sign(&self, message: &mut [u8]) {
        message[16] |= SIGNED as u8;
        message[SIGNATURE].fill(0);
        let signature = self.signature(message);
        message[SIGNATURE].copy_from_slice(&signature);
    }

    /// Whether the signature is right. It is gone afterwards.
    pub fn check(&self, message: &mut [u8]) -> bool {
        let mut sent = [0; 16];
        sent.copy_from_slice(&message[SIGNATURE]);
        message[SIGNATURE].fill(0);
        self.signature(message).ct_eq(&sent).into()
    }
}

/// A number that no two messages of a session have in common.
fn nonce(message: &[u8]) -> [u8; 12] {
    const CANCEL: u8 = 0xc;
    let mut nonce = [0; 12];
    set(&mut nonce, 0, &message[24..32]);
    let is_from_server = message[16] & FROM_SERVER as u8 != 0;
    let is_cancel = message[12] == CANCEL;
    nonce[8] = is_from_server as u8 | (is_cancel as u8) << 1;
    nonce
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::example;

    /// Keys that Microsoft documents.
    #[test]
    fn signing_keys_are_derived() {
        let key = example::bytes("7cd451825d0450d235424e44ba6e78cc");
        let derived = derive(&key.try_into().unwrap(), b"SMB2AESCMAC\0", b"SmbSign\0");
        let expected = example::bytes("0b7e9c5cac36c0f6ea9ab275298cedce");
        assert_eq!(derived, *expected);
        let derived = derive(&example::SESSION_KEY, b"SMBSigningKey\0", &example_hash());
        let expected = example::bytes("73fe7a9a77bef0bde49c650d8ccb5f76");
        assert_eq!(derived, *expected);
    }

    fn example_hash() -> Preauth {
        let mut hash = [0; 64];
        for message in [
            example::HELLO,
            example::WELCOME,
            example::SETUP_1,
            example::CHALLENGE_1,
            example::SETUP_2,
        ] {
            extend(&mut hash, &example::bytes(message));
        }
        hash
    }

    #[test]
    fn the_answer_of_windows_has_the_right_signature() {
        let expected = example::bytes(
            "0dd13628cc3ed218ef9df9772d436d0887ab9814bfae63a80aa845f36909db79\
             28622dddad522d9751640a459762c5a9d6bb084cbb3ce6bdadef5d5bce3c6c01",
        );
        assert_eq!(example_hash(), *expected);

        let algorithm = Algorithm::AesCmac;
        let signer = Signer::new(0x311, algorithm, &example::SESSION_KEY, &example_hash());
        let answer = example::bytes(example::DONE);
        assert!(signer.check(&mut answer.clone()));
        let mut again = answer.clone();
        signer.sign(&mut again);
        assert_eq!(again, answer);
        for at in [0, 30, 48, 63, answer.len() - 1] {
            let mut changed = answer.clone();
            changed[at] ^= 1;
            assert!(!signer.check(&mut changed));
        }
    }

    /// RFC 4493, RFC 4231 and the first case of the GCM specification.
    #[test]
    fn algorithms_are_the_right_ones() {
        let key = example::bytes("2b7e151628aed2a6abf7158809cf4f3c");
        let message = example::bytes("6bc1bee22e409f96e93d7e117393172a");
        let mac = Cmac::<Aes128>::new_from_slice(&key).unwrap();
        let hash = mac.chain_update(&message).finalize().into_bytes();
        let expected = example::bytes("070a16b46b4d4144f79bdd9dd04a287c");
        assert_eq!(hash.as_slice(), &expected[..]);

        let mac = hmac_sha256(b"Jefe").chain_update("what do ya want for nothing?");
        let expected = example::bytes("5bdcc146bf60754e6a042426089575c7");
        assert_eq!(mac.finalize().into_bytes()[..16], expected[..]);

        let cipher = Aes128Gcm::new(&[0; 16].into());
        let tag = cipher.encrypt_inout_detached(&[0; 12].into(), &[], (&mut [][..]).into());
        let expected = example::bytes("58e2fccefa7e3061367f1d57a4e7455a");
        assert_eq!(tag.unwrap().as_slice(), &expected[..]);
    }

    #[test]
    fn nonces_differ_by_direction_and_kind() {
        let mut message = [0; HEADER];
        message[24] = 7;
        assert_eq!(nonce(&message), [7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        message[16] = FROM_SERVER as u8;
        assert_eq!(nonce(&message)[8], 1);
        message[16] = 0;
        message[12] = 0xc;
        assert_eq!(nonce(&message)[8], 2);
    }
}
