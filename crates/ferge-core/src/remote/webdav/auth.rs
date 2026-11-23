//! Logging in to a WebDAV server with what it asks for in
//! `WWW-Authenticate`: HTTP Digest (RFC 7616, MD5 or SHA-256, `qop=auth`)
//! if it offers it, else Basic (RFC 7617). Basic goes only over TLS or
//! where the user agreed to plain HTTP, which `connect` settled before.

use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use base64ct::Encoding as _;
use md5::Md5;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};

/// One challenge of a `WWW-Authenticate` header: a scheme (in lower case)
/// and its parameters (names in lower case).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Challenge {
    pub(super) scheme: String,
    pub(super) params: Vec<(String, String)>,
}

impl Challenge {
    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The challenges in the `WWW-Authenticate` headers of an answer.
pub(super) fn challenges(headers: &http::HeaderMap) -> Vec<Challenge> {
    headers
        .get_all(http::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(parse_challenges)
        .collect()
}

/// Parses one `WWW-Authenticate` value, which may hold several challenges:
/// `Digest realm="x", nonce="y", Basic realm="x"`.
fn parse_challenges(value: &str) -> Vec<Challenge> {
    let mut challenges: Vec<Challenge> = Vec::new();
    let mut rest = value;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        let token_end = rest.find(|c: char| !is_token_char(c)).unwrap_or(rest.len());
        if token_end == 0 {
            break;
        }
        let token = &rest[..token_end];
        let after = rest[token_end..].trim_start_matches([' ', '\t']);
        if let Some(value_part) = after.strip_prefix('=')
            && let Some(current) = challenges.last_mut()
        {
            let value_part = value_part.trim_start_matches([' ', '\t']);
            let (value, remaining) = if let Some(quoted) = value_part.strip_prefix('"') {
                read_quoted(quoted)
            } else {
                let end = value_part
                    .find([',', ' ', '\t'])
                    .unwrap_or(value_part.len());
                (value_part[..end].to_owned(), &value_part[end..])
            };
            current.params.push((token.to_ascii_lowercase(), value));
            rest = remaining;
        } else {
            // A scheme; a token68 after one (`Negotiate abc==`) is read as
            // a parameter or a scheme of its own, which ferge ignores.
            challenges.push(Challenge {
                scheme: token.to_ascii_lowercase(),
                params: Vec::new(),
            });
            rest = &rest[token_end..];
        }
    }
    challenges
}

/// A quoted string after its opening quote: its value and what follows.
fn read_quoted(text: &str) -> (String, &str) {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((index, c)) = chars.next() {
        match c {
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    value.push(escaped);
                }
            }
            '"' => return (value, &text[index + 1..]),
            c => value.push(c),
        }
    }
    (value, "")
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// The digest algorithms ferge speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    Md5,
    Sha256,
}

impl Algorithm {
    fn hash(self, data: &str) -> String {
        let bytes = match self {
            Self::Md5 => Md5::digest(data.as_bytes()).to_vec(),
            Self::Sha256 => Sha256::digest(data.as_bytes()).to_vec(),
        };
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

/// A digest challenge as ferge answers it.
#[derive(Clone, Debug)]
struct DigestState {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    algorithm: Algorithm,
    /// `MD5-sess` or `SHA-256-sess`.
    session: bool,
    /// The algorithm as the server named it, to name it back.
    algorithm_name: Option<String>,
    /// Whether the server asked for `qop=auth`; without it, the RFC 2069
    /// form.
    qop: bool,
    /// Requests made with this nonce.
    count: u32,
}

impl DigestState {
    fn from(challenge: &Challenge) -> Option<Self> {
        let (algorithm, session) = match challenge.param("algorithm").map(str::to_ascii_uppercase) {
            None => (Algorithm::Md5, false),
            Some(name) => match name.as_str() {
                "MD5" => (Algorithm::Md5, false),
                "MD5-SESS" => (Algorithm::Md5, true),
                "SHA-256" => (Algorithm::Sha256, false),
                "SHA-256-SESS" => (Algorithm::Sha256, true),
                _ => return None,
            },
        };
        // `auth-int` alone would need a hash of every body: not offered.
        let qop = match challenge.param("qop") {
            None => false,
            Some(qop)
                if qop
                    .split(',')
                    .any(|qop| qop.trim().eq_ignore_ascii_case("auth")) =>
            {
                true
            }
            Some(_) => return None,
        };
        // Hashed user names (`userhash=true`) ferge does not send.
        if challenge
            .param("userhash")
            .is_some_and(|hash| hash.eq_ignore_ascii_case("true"))
        {
            return None;
        }
        Some(Self {
            realm: challenge.param("realm")?.to_owned(),
            nonce: challenge.param("nonce")?.to_owned(),
            opaque: challenge.param("opaque").map(str::to_owned),
            algorithm,
            session,
            algorithm_name: challenge.param("algorithm").map(str::to_owned),
            qop,
            count: 0,
        })
    }
}

/// How requests are signed: a user and password, sent the way the server
/// asked for.
pub(super) struct Login {
    user: String,
    password: SecretString,
    method: Mutex<Method>,
    /// Whether the server took it at least once.
    verified: AtomicBool,
}

enum Method {
    Basic,
    Digest(DigestState),
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// A login answering `challenges`: Digest if one can be answered (with
    /// SHA-256 rather than MD5), else Basic if offered. `None` if ferge
    /// speaks none of them.
    pub(super) fn new(
        user: &str,
        password: SecretString,
        challenges: &[Challenge],
    ) -> Option<Self> {
        Some(Self {
            user: user.to_owned(),
            password,
            method: Mutex::new(method_for(challenges)?),
            verified: AtomicBool::new(false),
        })
    }

    /// Whether ferge can answer one of `challenges`, so that asking for a
    /// password is worth it.
    pub(super) fn can_answer(challenges: &[Challenge]) -> bool {
        method_for(challenges).is_some()
    }

    /// Notes that the server took it.
    pub(super) fn mark_verified(&self) {
        self.verified.store(true, Ordering::Relaxed);
    }

    /// Whether the server took it at least once.
    pub(super) fn is_verified(&self) -> bool {
        self.verified.load(Ordering::Relaxed)
    }

    /// The scheme in use, for logs.
    pub(super) fn scheme(&self) -> &'static str {
        match *self.lock() {
            Method::Basic => "Basic",
            Method::Digest(_) => "Digest",
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Method> {
        self.method
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The `Authorization` header for a request with `method` to `uri` (the
    /// path and query as sent).
    pub(super) fn authorization(&self, method: &str, uri: &str) -> String {
        let mut state = self.lock();
        match &mut *state {
            Method::Basic => {
                let credentials = format!("{}:{}", self.user, self.password.expose_secret());
                format!(
                    "Basic {}",
                    base64ct::Base64::encode_string(credentials.as_bytes())
                )
            }
            Method::Digest(digest) => {
                digest.count = digest.count.wrapping_add(1);
                let cnonce = cnonce();
                digest_header(
                    digest,
                    &self.user,
                    self.password.expose_secret(),
                    method,
                    uri,
                    &cnonce,
                )
            }
        }
    }

    /// Takes the challenges of a refused request: `true` if the server
    /// only wants a new nonce (`stale=true`), so that the request is worth
    /// sending again; `false` if it refused the login.
    pub(super) fn renew(&self, challenges: &[Challenge]) -> bool {
        let mut state = self.lock();
        let Method::Digest(current) = &mut *state else {
            return false;
        };
        let fresh = challenges
            .iter()
            .filter(|challenge| challenge.scheme == "digest")
            .filter(|challenge| {
                challenge
                    .param("stale")
                    .is_some_and(|stale| stale.eq_ignore_ascii_case("true"))
            })
            .find_map(DigestState::from);
        match fresh {
            Some(fresh) => {
                *current = fresh;
                true
            }
            None => false,
        }
    }
}

/// How to answer `challenges`: Digest if one can be answered (with SHA-256
/// rather than MD5), else Basic if offered.
fn method_for(challenges: &[Challenge]) -> Option<Method> {
    let digest = challenges
        .iter()
        .filter(|challenge| challenge.scheme == "digest")
        .filter_map(DigestState::from)
        .max_by_key(|state| state.algorithm == Algorithm::Sha256);
    match digest {
        Some(state) => Some(Method::Digest(state)),
        None if challenges
            .iter()
            .any(|challenge| challenge.scheme == "basic") =>
        {
            Some(Method::Basic)
        }
        None => None,
    }
}

/// A client nonce: 16 random bytes in hex.
fn cnonce() -> String {
    let mut bytes = [0_u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes
        .iter()
        .fold(String::with_capacity(32), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The `Authorization` header of a digest login.
fn digest_header(
    digest: &DigestState,
    user: &str,
    password: &str,
    method: &str,
    uri: &str,
    cnonce: &str,
) -> String {
    let hash = |data: &str| digest.algorithm.hash(data);
    let mut secret = hash(&format!("{user}:{}:{password}", digest.realm));
    if digest.session {
        secret = hash(&format!("{secret}:{}:{cnonce}", digest.nonce));
    }
    let request = hash(&format!("{method}:{uri}"));
    let count = format!("{:08x}", digest.count);
    let response = if digest.qop {
        hash(&format!(
            "{secret}:{}:{count}:{cnonce}:auth:{request}",
            digest.nonce
        ))
    } else {
        hash(&format!("{secret}:{}:{request}", digest.nonce))
    };
    let quote = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
    let mut header = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{response}\"",
        quote(user),
        quote(&digest.realm),
        quote(&digest.nonce),
        quote(uri)
    );
    if let Some(name) = &digest.algorithm_name {
        let _ = write!(header, ", algorithm={name}");
    }
    if digest.qop {
        let _ = write!(header, ", qop=auth, nc={count}, cnonce=\"{cnonce}\"");
    }
    if let Some(opaque) = &digest.opaque {
        let _ = write!(header, ", opaque=\"{}\"", quote(opaque));
    }
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_several_challenges_in_one_header() {
        let challenges = parse_challenges(
            r#"Negotiate abc==, Digest realm="ferge, test", nonce="n\"1", qop="auth,auth-int", algorithm=MD5, Basic realm=x"#,
        );
        assert_eq!(
            challenges
                .iter()
                .map(|c| c.scheme.as_str())
                .collect::<Vec<_>>(),
            ["negotiate", "digest", "basic"]
        );
        assert_eq!(challenges[1].param("realm"), Some("ferge, test"));
        assert_eq!(challenges[1].param("nonce"), Some("n\"1"));
        assert_eq!(challenges[1].param("qop"), Some("auth,auth-int"));
        assert_eq!(challenges[1].param("algorithm"), Some("MD5"));
        assert_eq!(challenges[2].param("realm"), Some("x"));
    }

    #[test]
    fn answers_the_digest_example_of_rfc_7616() {
        // RFC 7616, section 3.9.1, with SHA-256 and with MD5.
        let challenge = |algorithm: &str| Challenge {
            scheme: "digest".into(),
            params: vec![
                ("realm".into(), "http-auth@example.org".into()),
                ("qop".into(), "auth, auth-int".into()),
                ("algorithm".into(), algorithm.into()),
                (
                    "nonce".into(),
                    "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".into(),
                ),
                (
                    "opaque".into(),
                    "FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS".into(),
                ),
            ],
        };
        let cnonce = "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ";
        for (algorithm, expected) in [
            (
                "SHA-256",
                "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1",
            ),
            ("MD5", "8ca523f5e9506fed4657c9700eebdbec"),
        ] {
            let mut state = DigestState::from(&challenge(algorithm)).unwrap();
            state.count = 1;
            let header = digest_header(
                &state,
                "Mufasa",
                "Circle of Life",
                "GET",
                "/dir/index.html",
                cnonce,
            );
            assert!(
                header.contains(&format!("response=\"{expected}\"")),
                "{algorithm}: {header}"
            );
            assert!(header.contains("nc=00000001"));
            assert!(header.contains("qop=auth,"));
        }
    }

    #[test]
    fn prefers_digest_and_renews_stale_nonces() {
        let challenges = parse_challenges(
            r#"Basic realm="r", Digest realm="r", nonce="a", algorithm=MD5, Digest realm="r", nonce="b", algorithm=SHA-256, qop="auth""#,
        );
        let login = Login::new("u", SecretString::from("p"), &challenges).unwrap();
        assert_eq!(login.scheme(), "Digest");
        let header = login.authorization("PROPFIND", "/x");
        assert!(header.contains("nonce=\"b\""), "{header}");
        assert!(header.contains("algorithm=SHA-256"));

        assert!(!login.renew(&parse_challenges(r#"Digest realm="r", nonce="c""#)));
        assert!(login.renew(&parse_challenges(
            r#"Digest realm="r", nonce="c", stale=TRUE"#
        )));
        assert!(login.authorization("GET", "/x").contains("nonce=\"c\""));

        let basic = Login::new(
            "u",
            SecretString::from("p"),
            &parse_challenges("Basic realm=r"),
        )
        .unwrap();
        assert_eq!(basic.authorization("GET", "/"), "Basic dTpw");
        assert!(!basic.renew(&challenges));
        assert!(Login::new("u", SecretString::from("p"), &parse_challenges("Bearer")).is_none());
        assert!(!Login::can_answer(&parse_challenges("Bearer, NTLM")));
        assert!(Login::can_answer(&challenges));
        assert!(
            Login::new(
                "u",
                SecretString::from("p"),
                &parse_challenges(r#"Digest realm="r", nonce="n", qop="auth-int""#)
            )
            .is_none(),
            "auth-int alone is not offered"
        );
    }
}
