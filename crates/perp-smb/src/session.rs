//! From the first message to a session, in which a client uses the shared folder.

use crate::connection::{Chain, Connection, MAX_DATA, put_done};
use crate::ntlm::{Handshake, Side, random};
use crate::signing::{Algorithm, Preauth, Signer, extend};
use crate::spnego::{self, Progress};
use crate::status::Status;
use crate::table::access;
use crate::time;
use crate::wire::{Answer, Command, Fields, HEADER, Put, Request, Result, put_header, text};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Versions of the protocol, the best one first.
const DIALECTS: [u16; 5] = [0x311, 0x302, 0x300, 0x210, 0x202];
/// Any version of SMB 2, which the client has to ask for again.
const ANY_DIALECT: u16 = 0x2ff;

/// Signatures are possible, and required.
const SECURITY_MODE: u16 = 3;
/// One request can be about more than 64 KiB.
const LARGE_REQUESTS: u32 = 4;
const SMALL_DATA: u32 = 1 << 16;

/// Kinds of additions to the first message.
const PREAUTH: u16 = 1;
const SIGNING: u16 = 8;
const SHA_512: u16 = 1;

const MAX_SESSIONS: usize = 16;
const MAX_TREES: usize = 32;
/// Connections with this many wrong passwords are ended.
const MAX_FAILURES: u32 = 5;
const DELAY: Duration = Duration::from_millis(100);
const LONGEST_DELAY: Duration = Duration::from_secs(2);

/// The name of the share that only has pipes, for questions about the server.
pub const PIPES: &str = "IPC$";

/// What both sides agreed on, and what the client said about itself.
pub struct Terms {
    pub dialect: u16,
    algorithm: Algorithm,
    capabilities: u32,
    client: [u8; 16],
    security_mode: u16,
    dialects: Vec<u16>,
    /// How many logins failed on this connection.
    failures: u32,
}

/// A client that logs in or has logged in.
pub struct Session {
    login: Option<Login>,
    preauth: Preauth,
    /// Only there after the login.
    pub signer: Option<Arc<Signer>>,
    pub trees: HashMap<u32, Tree>,
}

struct Login {
    handshake: Handshake,
    /// The ways to log in that the client offered.
    ways: Vec<u8>,
}

/// Something that a client is connected to.
#[derive(Clone, Copy, PartialEq)]
pub enum Tree {
    Files,
    Pipes,
}

fn capabilities(dialect: u16) -> u32 {
    const LEASES: u32 = 2;
    if dialect == 0x202 {
        0
    } else {
        LARGE_REQUESTS | LEASES
    }
}

impl Connection<'_> {
    /// Answers clients that start with SMB 1 and mention that they know better versions.
    pub fn answer_old_hello(&mut self, message: &[u8], out: &mut Vec<u8>) -> Result<()> {
        const NEGOTIATE: u8 = 0x72;
        let knows = |name: &[u8]| message.windows(name.len()).any(|it| it == name);
        let is_hello = self.terms.is_none() && Fields(message).u8(4)? == NEGOTIATE;
        if !is_hello || !knows(b"\x02SMB 2.???\0") {
            return Err(Status::NOT_SUPPORTED);
        }
        let start = out.len();
        out.zeros(HEADER);
        self.put_welcome(out, ANY_DIALECT, &[])?;
        let request = Request {
            message: Fields(&[]),
            command: Command::Negotiate,
            flags: 0,
            id: 0,
            session: 0,
            tree: 0,
            async_id: 0,
            charge: 0,
            credits: 1,
        };
        let answer = Answer {
            status: Status::SUCCESS,
            credits: 1,
            async_id: None,
        };
        put_header(&mut out[start..], &request, &answer);
        Ok(())
    }

    pub fn negotiate(&mut self, request: &Request<'_>, out: &mut Vec<u8>) -> Result<Status> {
        let message = request.message;
        let count = usize::from(message.u16(66)?);
        let dialects: Vec<u16> = (0..count)
            .map(|number| message.u16(100 + 2 * number))
            .collect::<Result<_>>()?;
        let dialect = *DIALECTS
            .iter()
            .find(|dialect| dialects.contains(dialect))
            .ok_or(Status::NOT_SUPPORTED)?;

        let mut algorithm = match dialect {
            ..0x300 => Algorithm::HmacSha256,
            _ => Algorithm::AesCmac,
        };
        let mut additions = Vec::new();
        if dialect == 0x311 {
            let offered = self.read_additions(message)?;
            additions.push((PREAUTH, {
                let mut data = Vec::new();
                let salt: [u8; 32] = random()?;
                data.u16(1);
                data.u16(salt.len() as u16);
                data.u16(SHA_512);
                data.bytes(&salt);
                data
            }));
            if let Some(chosen) = offered {
                algorithm = chosen;
                let mut data = Vec::new();
                data.u16(1);
                data.u16(chosen as u16);
                additions.push((SIGNING, data));
            }
        }
        self.put_welcome(out, dialect, &additions)?;
        self.terms = Some(Terms {
            dialect,
            algorithm,
            capabilities: message.u32(72)?,
            client: message.array(76)?,
            security_mode: message.u16(68)?,
            dialects,
            failures: 0,
        });
        extend(&mut self.preauth, message.0);
        Ok(Status::SUCCESS)
    }

    /// Checks that the client can protect the login, and chooses how to sign if it leaves that to
    /// us.
    fn read_additions(&self, message: Fields<'_>) -> Result<Option<Algorithm>> {
        let mut at = message.u32(92)? as usize;
        let mut is_protected = false;
        let mut algorithm = None;
        for _ in 0..message.u16(96)? {
            let len = usize::from(message.u16(at + 2)?);
            let data = Fields(message.bytes(at + 8, len)?);
            let numbers = |at: usize| -> Result<Vec<u16>> {
                (0..usize::from(data.u16(0)?))
                    .map(|number| data.u16(at + 2 * number))
                    .collect()
            };
            match message.u16(at)? {
                PREAUTH => is_protected |= numbers(4)?.contains(&SHA_512),
                SIGNING => {
                    let offered = numbers(2)?;
                    let known = [
                        Algorithm::AesGmac,
                        Algorithm::AesCmac,
                        Algorithm::HmacSha256,
                    ];
                    let best = known.into_iter().find(|it| offered.contains(&(*it as u16)));
                    algorithm = Some(best.ok_or(Status::NOT_SUPPORTED)?);
                }
                _ => {}
            }
            at = (at + 8 + len).next_multiple_of(8);
        }
        if !is_protected {
            return Err(Status::INVALID_PARAMETER);
        }
        Ok(algorithm)
    }

    fn put_welcome(
        &self,
        out: &mut Vec<u8>,
        dialect: u16,
        additions: &[(u16, Vec<u8>)],
    ) -> Result<()> {
        const FIXED: usize = HEADER + 64;
        let start = out.len() - HEADER;
        let offer = spnego::offer();
        let additions_at = (FIXED + offer.len()).next_multiple_of(8);
        let max = if dialect == 0x202 {
            SMALL_DATA
        } else {
            MAX_DATA
        };

        out.u16(65);
        out.u16(SECURITY_MODE);
        out.u16(dialect);
        out.u16(additions.len() as u16);
        out.bytes(&self.server.id);
        out.u32(capabilities(dialect));
        (0..3).for_each(|_| out.u32(max));
        out.u64(time::now());
        out.u64(0);
        out.u16(FIXED as u16);
        out.u16(offer.len() as u16);
        out.u32(if additions.is_empty() {
            0
        } else {
            additions_at as u32
        });
        out.bytes(&offer);
        for (kind, data) in additions {
            out.align(start, 8);
            out.u16(*kind);
            out.u16(data.len() as u16);
            out.u32(0);
            out.bytes(data);
        }
        Ok(())
    }

    /// Lets the client make sure that nobody changed what it said at the beginning.
    pub fn validate_terms(&mut self, input: &[u8]) -> Result<Vec<u8>> {
        let terms = self.terms.as_ref().ok_or(Status::INVALID_PARAMETER)?;
        let input = Fields(input);
        let mut expected = Vec::new();
        expected.u32(terms.capabilities);
        expected.bytes(&terms.client);
        expected.u16(terms.security_mode);
        expected.u16(terms.dialects.len() as u16);
        for dialect in &terms.dialects {
            expected.u16(*dialect);
        }
        if input.bytes(0, expected.len())? != expected {
            self.is_ending = true;
            return Err(Status::ACCESS_DENIED);
        }
        let mut out = Vec::new();
        out.u32(capabilities(terms.dialect));
        out.bytes(&self.server.id);
        out.u16(SECURITY_MODE);
        out.u16(terms.dialect);
        Ok(out)
    }

    pub fn set_up_session(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        const BINDING: u8 = 1;
        let message = request.message;
        if message.u8(66)? & BINDING != 0 {
            return Err(Status::REQUEST_NOT_ACCEPTED);
        }
        let blob = message.part(message.u16(76)?.into(), message.u16(78)?.into())?;
        let previous = message.u64(80)?;
        if request.session == 0 {
            if self.sessions.len() >= MAX_SESSIONS {
                return Err(Status::INSUFFICIENT_RESOURCES);
            }
            chain.session = self.server.last_session.fetch_add(1, Ordering::Relaxed) + 1;
            let session = Session {
                login: None,
                preauth: self.preauth,
                signer: None,
                trees: HashMap::new(),
            };
            self.sessions.insert(chain.session, session);
        }
        let session = self.sessions.get_mut(&chain.session);
        let session = session.ok_or(Status::USER_SESSION_DELETED)?;
        extend(&mut session.preauth, message.0);

        let (status, answer) = match self.log_in(chain.session, blob) {
            Ok(result) => result,
            Err(status) => {
                self.end_session(chain.session);
                self.punish();
                return Err(status);
            }
        };
        if status == Status::SUCCESS {
            self.server
                .replace_session(chain.session, self.id, previous);
        }
        const FIXED: usize = HEADER + 8;
        out.u16(9);
        out.u16(0);
        out.u16(FIXED as u16);
        out.u16(answer.len() as u16);
        out.bytes(&answer);
        Ok(status)
    }

    /// Takes the next step of a login, and returns what to tell the client.
    fn log_in(&mut self, id: u64, blob: &[u8]) -> Result<(Status, Vec<u8>)> {
        const FIRST: u32 = 1;
        let session = self.sessions.get_mut(&id);
        let session = session.ok_or(Status::USER_SESSION_DELETED)?;
        let terms = self.terms.as_ref().ok_or(Status::INVALID_PARAMETER)?;
        let token = spnego::parse(blob)?;
        let more = Status::MORE_PROCESSING_REQUIRED;

        let message = token.message.filter(|message| {
            let is_ntlm = message.starts_with(crate::ntlm::SIGNATURE);
            is_ntlm || !token.is_wrapped
        });
        let Some(message) = message else {
            // It would have liked another way, but can still take ours.
            return Ok((more, spnego::answer(Progress::Incomplete, None, None)));
        };
        if Fields(message).u32(8)? == FIRST {
            let handshake = Handshake::new(message, "PERPENDICULARS", random()?)?;
            let challenge = handshake.challenge();
            let answer = if token.is_wrapped {
                spnego::answer(Progress::Incomplete, Some(challenge), None)
            } else {
                challenge.to_vec()
            };
            session.login = Some(Login {
                handshake,
                ways: token.ways.unwrap_or_default().to_vec(),
            });
            return Ok((more, answer));
        }

        let login = session.login.take().ok_or(Status::INVALID_PARAMETER)?;
        let result = login.handshake.finish(message, &self.server.account)?;
        if let Some(signature) = token.signature
            && !result.is_signed(Side::Client, &login.ways, signature)
        {
            return Err(Status::LOGON_FAILURE);
        }
        self.server.failures.store(0, Ordering::Relaxed);
        // Whoever only proves again who they are keeps the key.
        session.signer.get_or_insert_with(|| {
            Arc::new(Signer::new(
                terms.dialect,
                terms.algorithm,
                &result.key,
                &session.preauth,
            ))
        });
        let signature = token
            .signature
            .map(|_| result.sign(Side::Server, &login.ways));
        let answer = if token.is_wrapped {
            spnego::answer(
                Progress::Complete,
                None,
                signature.as_ref().map(|it| &it[..]),
            )
        } else {
            Vec::new()
        };
        Ok((Status::SUCCESS, answer))
    }

    /// Makes trying out passwords slow, on this connection and on new ones.
    fn punish(&mut self) {
        let failures = self.server.failures.fetch_add(1, Ordering::Relaxed) + 1;
        std::thread::sleep(DELAY.saturating_mul(failures).min(LONGEST_DELAY));
        if let Some(terms) = &mut self.terms {
            terms.failures += 1;
            self.is_ending |= terms.failures >= MAX_FAILURES;
        }
    }

    /// Notes the answer to a step of a login, and finds the key to sign it with.
    pub fn after_setup(
        &mut self,
        request: &Request<'_>,
        status: Status,
        answer: &[u8],
    ) -> Option<Arc<Signer>> {
        let session = self.sessions.get_mut(&request.session)?;
        if status == Status::SUCCESS {
            return session.signer.clone();
        }
        extend(&mut session.preauth, answer);
        None
    }

    fn end_session(&mut self, id: u64) {
        self.sessions.remove(&id);
        self.handles.retain(|_, handle| handle.session != id);
        self.leases.tidy();
        self.server.connections().sessions.remove(&id);
        self.is_due = true;
    }

    pub fn log_off(&mut self, request: &Request<'_>, out: &mut Vec<u8>) -> Result<Status> {
        self.end_session(request.session);
        // The next one may use the same connection, and gets as much time as the first.
        self.started = Instant::now();
        put_done(out);
        Ok(Status::SUCCESS)
    }

    pub fn connect_tree(
        &mut self,
        request: &Request<'_>,
        chain: &mut Chain,
        out: &mut Vec<u8>,
    ) -> Result<Status> {
        const FOLDER: u8 = 1;
        const PIPE: u8 = 2;
        /// Clients should not keep copies for the time without a connection.
        const NO_CACHING: u32 = 0x30;

        let message = request.message;
        let path = message.part(message.u16(68)?.into(), message.u16(70)?.into())?;
        let path = text(path).ok_or(Status::BAD_NETWORK_NAME)?;
        let name = path.rsplit('\\').next().unwrap_or_default();
        let is_named = |share: &str| name.to_lowercase() == share.to_lowercase();
        let (tree, kind, rights) = if is_named(&self.server.share) {
            (Tree::Files, FOLDER, self.server.files.most())
        } else if is_named(PIPES) {
            (Tree::Pipes, PIPE, access::ALL)
        } else {
            return Err(Status::BAD_NETWORK_NAME);
        };

        let id = self.next_id() as u32;
        let session = self.sessions.get_mut(&request.session);
        let trees = &mut session.ok_or(Status::USER_SESSION_DELETED)?.trees;
        if trees.len() >= MAX_TREES {
            return Err(Status::INSUFFICIENT_RESOURCES);
        }
        trees.insert(id, tree);
        chain.tree = id;

        out.u16(16);
        out.u8(kind);
        out.u8(0);
        out.u32(NO_CACHING);
        out.u32(0);
        out.u32(rights);
        Ok(Status::SUCCESS)
    }

    /// What the tree of a request is.
    pub fn tree(&self, request: &Request<'_>) -> Result<Tree> {
        let session = self.sessions.get(&request.session);
        let session = session.ok_or(Status::USER_SESSION_DELETED)?;
        let tree = session.trees.get(&request.tree).copied();
        tree.ok_or(Status::NETWORK_NAME_DELETED)
    }

    pub fn disconnect_tree(&mut self, request: &Request<'_>, out: &mut Vec<u8>) -> Result<Status> {
        self.tree(request)?;
        if let Some(session) = self.sessions.get_mut(&request.session) {
            session.trees.remove(&request.tree);
        }
        self.handles
            .retain(|_, handle| (handle.session, handle.tree) != (request.session, request.tree));
        self.leases.tidy();
        self.is_due = true;
        put_done(out);
        Ok(Status::SUCCESS)
    }
}
