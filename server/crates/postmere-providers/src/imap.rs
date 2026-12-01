//! Password-authenticated IMAP and SMTP for iCloud Mail and other standard
//! mail servers. Every connection uses certificate-verified TLS; plaintext
//! IMAP and SMTP are never attempted. No server response, address or password
//! is included in an error, log, or response to the desktop client.
//!
//! An IMAP message is identified by `UIDVALIDITY:UID:folder`. Moving a message
//! gives it a new UID, so a move reports the replacement identifier just as a
//! Microsoft Graph move does.
use crate::{
    Address, Attachment, Message, MessagePage, Mutation, Outgoing, Provider, ProviderError,
    SyncBatch, SyncCheckpoint, build_mime, decoded_header, delivery_headers, has_list_id,
    header_values, message_ids, parse_addresses, received_text, stable_id, valid_email,
};
use async_imap::imap_proto::NameAttribute;
use async_imap::{error::Error as ImapError, types::Flag};
use chrono::{DateTime, Duration, Utc};
use futures_util::TryStreamExt;
use mailparse::{DispositionType, MailHeaderMap, ParsedMail};
use postmere_core::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

type Session = async_imap::Session<TlsStream<TcpStream>>;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// Larger messages are cached from their headers alone.
const MAX_FETCH_BYTES: u32 = 25 * 1024 * 1024;
/// Recent messages whose flags are compared on each check, per folder.
const FLAG_WINDOW: usize = 300;
const FLAG_CHECK_INTERVAL: i64 = 2;
const FOLDER_REFRESH_HOURS: i64 = 6;
/// Folders synchronized into Postmere mailboxes, in import priority.
const ROLES: [&str; 5] = ["inbox", "sent", "archive", "junk", "trash"];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SmtpSecurity {
    /// Implicit TLS from the first byte, usually port 465.
    Tls,
    /// A required STARTTLS upgrade, usually port 587.
    Starttls,
}

/// The sign-in for one mailbox. It is stored only inside the account's sealed
/// credentials, where OAuth providers keep their access token.
#[derive(Clone, Serialize, Deserialize)]
pub struct MailServer {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_username: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: SmtpSecurity,
    pub smtp_username: String,
    pub password: String,
}
impl Drop for MailServer {
    fn drop(&mut self) {
        self.password.zeroize();
        self.imap_username.zeroize();
        self.smtp_username.zeroize();
    }
}

impl MailServer {
    pub fn to_token(&self) -> Result<Zeroizing<String>, ProviderError> {
        serde_json::to_string(self)
            .map(Zeroizing::new)
            .map_err(|_| ProviderError::InvalidResponse)
    }
    pub fn from_token(token: &str) -> Result<Self, ProviderError> {
        serde_json::from_str(token).map_err(|_| ProviderError::Unauthorized)
    }
}

/// What a person enters to connect a password-based account.
#[derive(Default)]
pub struct PasswordSignIn {
    pub email: String,
    pub password: String,
    /// The IMAP and SMTP user name, when it is not the email address.
    pub username: Option<String>,
    pub imap_host: Option<String>,
    pub imap_port: Option<u16>,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
    pub smtp_security: Option<SmtpSecurity>,
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.contains('.')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn valid_secret(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

/// Candidate sign-ins to try in order. iCloud documents the address name for
/// IMAP on its own domains; the full address works for most accounts.
pub fn sign_in_candidates(
    provider: Provider,
    input: &PasswordSignIn,
) -> Result<Vec<MailServer>, ProviderError> {
    let email = input.email.trim().to_lowercase();
    if !valid_email(&email) || !valid_secret(&input.password, 1_024) {
        return Err(ProviderError::Rejected);
    }
    let username = input
        .username
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    if username.is_some_and(|u| !valid_secret(u, 320)) {
        return Err(ProviderError::Rejected);
    }
    let login = username.unwrap_or(&email).to_owned();
    match provider {
        Provider::Icloud => {
            let server = |imap_username: String| MailServer {
                imap_host: "imap.mail.me.com".into(),
                imap_port: 993,
                imap_username,
                smtp_host: "smtp.mail.me.com".into(),
                smtp_port: 587,
                smtp_security: SmtpSecurity::Starttls,
                smtp_username: login.clone(),
                password: input.password.clone(),
            };
            let mut candidates = vec![server(login.clone())];
            if let Some((name, domain)) = login.split_once('@')
                && ["icloud.com", "me.com", "mac.com"].contains(&domain)
            {
                candidates.push(server(name.to_owned()));
            }
            Ok(candidates)
        }
        Provider::Imap => {
            let imap_host = input
                .imap_host
                .as_deref()
                .map(|h| h.trim().trim_end_matches('.').to_lowercase())
                .filter(|h| valid_host(h))
                .ok_or(ProviderError::Rejected)?;
            let smtp_host = input
                .smtp_host
                .as_deref()
                .map(|h| h.trim().trim_end_matches('.').to_lowercase())
                .filter(|h| valid_host(h))
                .ok_or(ProviderError::Rejected)?;
            let imap_port = input.imap_port.unwrap_or(993);
            let smtp_port = input.smtp_port.unwrap_or(587);
            if imap_port == 0 || smtp_port == 0 {
                return Err(ProviderError::Rejected);
            }
            let smtp_security = input.smtp_security.unwrap_or(if smtp_port == 465 {
                SmtpSecurity::Tls
            } else {
                SmtpSecurity::Starttls
            });
            Ok(vec![MailServer {
                imap_host,
                imap_port,
                imap_username: login.clone(),
                smtp_host,
                smtp_port,
                smtp_security,
                smtp_username: login,
                password: input.password.clone(),
            }])
        }
        Provider::Gmail | Provider::Microsoft => Err(ProviderError::Rejected),
    }
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_address(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// Resolve once and connect to that address, so a later DNS answer cannot
/// redirect the connection to this server's private network.
async fn resolve(state: &AppState, host: &str, port: u16) -> Result<SocketAddr, ProviderError> {
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ProviderError::Unavailable)?
        .collect();
    if addresses.is_empty() {
        return Err(ProviderError::Unavailable);
    }
    if !state.config.allow_private_mail_hosts && addresses.iter().any(|a| !public_address(a.ip())) {
        return Err(ProviderError::Rejected);
    }
    Ok(addresses[0])
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
            .unwrap_or_else(|_| {
                // The bundled ring provider always supports the safe defaults.
                unreachable!("ring supports the default TLS versions")
            });
            Arc::new(config)
        })
        .clone()
}

fn imap_error(error: ImapError) -> ProviderError {
    match error {
        ImapError::No(_) | ImapError::Bad(_) | ImapError::Validate(_) | ImapError::Append => {
            ProviderError::Rejected
        }
        ImapError::Parse(_) => ProviderError::InvalidResponse,
        _ => ProviderError::Unavailable,
    }
}

async fn timed<T>(
    future: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|_| ProviderError::Unavailable)?
}

async fn connect(state: &AppState, server: &MailServer) -> Result<Session, ProviderError> {
    timed(async {
        let address = resolve(state, &server.imap_host, server.imap_port).await?;
        let tcp = TcpStream::connect(address)
            .await
            .map_err(|_| ProviderError::Unavailable)?;
        let name = rustls::pki_types::ServerName::try_from(server.imap_host.clone())
            .map_err(|_| ProviderError::Rejected)?;
        let tls = TlsConnector::from(tls_config())
            .connect(name, tcp)
            .await
            .map_err(|_| ProviderError::Unavailable)?;
        let mut client = async_imap::Client::new(tls);
        client
            .read_response()
            .await
            .map_err(|_| ProviderError::Unavailable)?
            .ok_or(ProviderError::Unavailable)?;
        client
            .login(&server.imap_username, &server.password)
            .await
            .map_err(|(error, _)| match error {
                ImapError::No(_) => ProviderError::Unauthorized,
                other => imap_error(other),
            })
    })
    .await
}

async fn logout(mut session: Session) {
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), session.logout()).await;
}

/// Confirms both the IMAP and SMTP sign-ins before an account is saved.
pub async fn verify(state: &AppState, server: &MailServer) -> Result<(), ProviderError> {
    let session = connect(state, server).await?;
    logout(session).await;
    let transport = smtp_transport(state, server).await?;
    match timed(async {
        transport
            .test_connection()
            .await
            .map_err(|error| smtp_error(&error))
    })
    .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(ProviderError::Unavailable),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ImapFolder {
    pub name: String,
    pub role: String,
    pub uid_validity: u32,
    /// The highest UID imported.
    pub last_uid: u32,
    /// The lowest UID imported; older mail is backfilled below it.
    pub oldest_uid: Option<u32>,
    pub backfill_done: bool,
    /// `[uid, flags]` for the newest imported messages, to notice changes
    /// made in other mail apps.
    pub recent: Vec<[u32; 2]>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ImapSyncState {
    pub folders: Vec<ImapFolder>,
    pub folders_refreshed_at: Option<DateTime<Utc>>,
    pub flags_checked_at: Option<DateTime<Utc>>,
}

fn role_for(name: &str, attributes: &[NameAttribute<'_>]) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("INBOX") {
        return Some("inbox");
    }
    for attribute in attributes {
        match attribute {
            NameAttribute::Sent => return Some("sent"),
            NameAttribute::Trash => return Some("trash"),
            NameAttribute::Junk => return Some("junk"),
            NameAttribute::Archive => return Some("archive"),
            NameAttribute::Drafts => return Some("drafts"),
            _ => {}
        }
    }
    let leaf = name
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    match leaf.as_str() {
        "sent" | "sent messages" | "sent items" | "sent mail" => Some("sent"),
        "trash" | "deleted messages" | "deleted items" | "bin" => Some("trash"),
        "junk" | "spam" | "junk e-mail" | "junk email" | "bulk mail" => Some("junk"),
        "archive" | "archives" => Some("archive"),
        "drafts" => Some("drafts"),
        _ => None,
    }
}

/// Map each Postmere mailbox to one IMAP folder. Special-use attributes win
/// over conventional names.
async fn discover_folders(session: &mut Session) -> Result<Vec<(String, String)>, ProviderError> {
    let names: Vec<_> = session
        .list(Some(""), Some("*"))
        .await
        .map_err(imap_error)?
        .try_collect()
        .await
        .map_err(imap_error)?;
    let mut by_role: Vec<(String, String, bool)> = vec![];
    for name in &names {
        let attributes = name.attributes();
        if attributes
            .iter()
            .any(|a| matches!(a, NameAttribute::NoSelect))
        {
            continue;
        }
        let Some(role) = role_for(name.name(), attributes) else {
            continue;
        };
        if !ROLES.contains(&role) {
            continue;
        }
        let special = name.name().eq_ignore_ascii_case("INBOX")
            || attributes.iter().any(|a| {
                matches!(
                    a,
                    NameAttribute::Sent
                        | NameAttribute::Trash
                        | NameAttribute::Junk
                        | NameAttribute::Archive
                )
            });
        match by_role.iter_mut().find(|(r, _, _)| r == role) {
            Some(existing) if special && !existing.2 => {
                *existing = (role.into(), name.name().into(), special)
            }
            Some(_) => {}
            None => by_role.push((role.into(), name.name().into(), special)),
        }
    }
    if !by_role.iter().any(|(role, _, _)| role == "inbox") {
        by_role.push(("inbox".into(), "INBOX".into(), true));
    }
    by_role.sort_by_key(|(role, _, _)| ROLES.iter().position(|r| r == role));
    Ok(by_role
        .into_iter()
        .map(|(role, name, _)| (role, name))
        .collect())
}

fn message_id(validity: u32, uid: u32, folder: &str) -> String {
    format!("{validity}:{uid}:{folder}")
}

fn parse_message_id(id: &str) -> Result<(u32, u32, &str), ProviderError> {
    let mut parts = id.splitn(3, ':');
    let validity = parts.next().and_then(|v| v.parse().ok());
    let uid = parts.next().and_then(|v| v.parse().ok());
    let folder = parts
        .next()
        .filter(|f| !f.is_empty() && f.len() <= 1_000 && !f.chars().any(char::is_control));
    match (validity, uid, folder) {
        (Some(validity), Some(uid), Some(folder)) if uid > 0 => Ok((validity, uid, folder)),
        _ => Err(ProviderError::NotFound),
    }
}

const SEEN: u32 = 1;
const FLAGGED: u32 = 2;

fn flag_bits<'a>(flags: impl Iterator<Item = Flag<'a>>) -> u32 {
    flags.fold(0, |bits, flag| match flag {
        Flag::Seen => bits | SEEN,
        Flag::Flagged => bits | FLAGGED,
        _ => bits,
    })
}

/// Compress UIDs into an IMAP sequence set such as `4:7,9`.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = vec![];
    let mut index = 0;
    while index < sorted.len() {
        let start = sorted[index];
        let mut end = start;
        while index + 1 < sorted.len() && sorted[index + 1] == end + 1 {
            index += 1;
            end = sorted[index];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
        index += 1;
    }
    parts.join(",")
}

fn quoted(value: &str) -> Result<String, ProviderError> {
    if value.len() > 1_000 || value.chars().any(|c| c.is_control()) {
        return Err(ProviderError::Rejected);
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

struct Fetched {
    uid: u32,
    flags: u32,
    raw: Option<Vec<u8>>,
    internal_date: Option<DateTime<Utc>>,
}

/// Fetch whole messages for the selected folder. Oversized messages are
/// fetched as headers only so one large mail cannot stall synchronization.
async fn fetch_uids(session: &mut Session, uids: &[u32]) -> Result<Vec<Fetched>, ProviderError> {
    if uids.is_empty() {
        return Ok(vec![]);
    }
    let sizes: Vec<(u32, u32)> = session
        .uid_fetch(uid_set(uids), "(UID RFC822.SIZE)")
        .await
        .map_err(imap_error)?
        .try_filter_map(|f| async move { Ok(f.uid.map(|uid| (uid, f.size.unwrap_or(0)))) })
        .try_collect()
        .await
        .map_err(imap_error)?;
    let (whole, large): (Vec<_>, Vec<_>) = sizes
        .into_iter()
        .filter(|(uid, _)| uids.contains(uid))
        .partition(|(_, size)| *size <= MAX_FETCH_BYTES);
    let mut fetched = vec![];
    for (set, query) in [
        (
            whole.iter().map(|(uid, _)| *uid).collect::<Vec<_>>(),
            "(UID FLAGS INTERNALDATE BODY.PEEK[])",
        ),
        (
            large.iter().map(|(uid, _)| *uid).collect(),
            "(UID FLAGS INTERNALDATE BODY.PEEK[HEADER])",
        ),
    ] {
        if set.is_empty() {
            continue;
        }
        let rows: Vec<Fetched> = session
            .uid_fetch(uid_set(&set), query)
            .await
            .map_err(imap_error)?
            .try_filter_map(|f| async move {
                let Some(uid) = f.uid else { return Ok(None) };
                Ok(Some(Fetched {
                    uid,
                    flags: flag_bits(f.flags()),
                    raw: f.body().or_else(|| f.header()).map(<[u8]>::to_vec),
                    internal_date: f.internal_date().map(|d| d.with_timezone(&Utc)),
                }))
            })
            .try_collect()
            .await
            .map_err(imap_error)?;
        fetched.extend(rows);
    }
    Ok(fetched)
}

fn normalize_fetched(
    account: Uuid,
    folder: &ImapFolder,
    fetched: &Fetched,
) -> Result<Message, ProviderError> {
    let raw = fetched
        .raw
        .as_deref()
        .ok_or(ProviderError::InvalidResponse)?;
    normalize_raw(
        account,
        &message_id(folder.uid_validity, fetched.uid, &folder.name),
        raw,
        fetched.flags,
        fetched.internal_date,
        &folder.role,
    )
}

fn is_calendar(mime: &str) -> bool {
    matches!(
        mime,
        "text/calendar" | "application/ics" | "application/icalendar"
    )
}

fn part_filename(part: &ParsedMail<'_>) -> Option<String> {
    let disposition = part.get_content_disposition();
    disposition
        .params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"))
        .map(|name| decoded_header(name))
        .filter(|name| !name.trim().is_empty())
}

/// Leaf parts presented as attachments, in a stable document order. Their
/// position is the attachment's provider identifier.
fn is_attachment(part: &ParsedMail<'_>) -> bool {
    let mime = part.ctype.mimetype.to_ascii_lowercase();
    if mime.starts_with("multipart/") {
        return false;
    }
    let attached = part.get_content_disposition().disposition == DispositionType::Attachment;
    attached
        || part_filename(part).is_some()
        || is_calendar(&mime)
        || !(mime == "text/plain" || mime == "text/html")
}

fn visit<'a>(
    part: &'a ParsedMail<'a>,
    depth: usize,
    each: &mut impl FnMut(&'a ParsedMail<'a>),
) -> Result<(), ProviderError> {
    if depth > 40 {
        return Err(ProviderError::InvalidResponse);
    }
    if part
        .ctype
        .mimetype
        .to_ascii_lowercase()
        .starts_with("multipart/")
    {
        for child in &part.subparts {
            visit(child, depth + 1, each)?;
        }
    } else {
        each(part);
    }
    Ok(())
}

fn thread_id(root: Option<&str>, fallback: &str) -> String {
    let digest = Sha256::digest(root.unwrap_or(fallback).as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("t{hex}")
}

pub(crate) fn normalize_raw(
    account: Uuid,
    id: &str,
    raw: &[u8],
    flags: u32,
    internal_date: Option<DateTime<Utc>>,
    mailbox: &str,
) -> Result<Message, ProviderError> {
    let parsed = mailparse::parse_mail(raw).map_err(|_| ProviderError::InvalidResponse)?;
    let headers = json!({
        "headers": parsed.headers.iter().map(|h| json!({"name": h.get_key(), "value": h.get_value()})).collect::<Vec<Value>>()
    });
    let header = |name: &str| header_values(&headers, name).join(", ");
    let mut text = String::new();
    let mut html = String::new();
    let mut attachments = vec![];
    let mut index = 0usize;
    visit(&parsed, 0, &mut |part| {
        let mime = part.ctype.mimetype.to_ascii_lowercase();
        if is_attachment(part) {
            attachments.push(Attachment {
                id: stable_id(account, "attachment", &format!("{id}:{index}")),
                filename: part_filename(part).unwrap_or_else(|| {
                    if is_calendar(&mime) {
                        "Invitation.ics".into()
                    } else if mime == "message/rfc822" {
                        "Message.eml".into()
                    } else {
                        "Attachment".into()
                    }
                }),
                mime_type: mime,
                size_bytes: part.get_body_raw().map_or(0, |b| b.len() as i64),
                provider_attachment_id: Some(index.to_string()),
                inline_data_base64: None,
            });
            index += 1;
            return;
        }
        let output = if mime == "text/html" {
            &mut html
        } else {
            &mut text
        };
        if let Ok(body) = part.get_body() {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&body);
        }
    })?;
    let (text_body, preview) = received_text(&text, &html, "");
    let rfc_message_id = message_ids(&header("Message-ID")).into_iter().next();
    let in_reply_to = message_ids(&header("In-Reply-To")).into_iter().next();
    let references = message_ids(&header("References"));
    let root = references
        .first()
        .or(in_reply_to.as_ref())
        .or(rfc_message_id.as_ref())
        .map(String::as_str);
    let sent_at = internal_date
        .or_else(|| {
            mailparse::dateparse(&header("Date"))
                .ok()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        })
        .unwrap_or_else(Utc::now);
    Ok(Message {
        id: stable_id(account, "message", id),
        account_id: account,
        provider_message_id: id.into(),
        provider_thread_id: thread_id(root, id),
        subject: parsed
            .headers
            .get_first_value("Subject")
            .unwrap_or_default(),
        from: parse_addresses(&header("From"))
            .into_iter()
            .next()
            .unwrap_or(Address {
                name: None,
                email: String::new(),
            }),
        to: parse_addresses(&header("To")),
        cc: parse_addresses(&header("Cc")),
        bcc: parse_addresses(&header("Bcc")),
        text_body,
        html_body: (!html.is_empty()).then_some(html),
        preview,
        sent_at,
        is_read: flags & SEEN != 0,
        is_starred: flags & FLAGGED != 0,
        mailbox: mailbox.into(),
        provider_labels: Vec::new(),
        categories: Vec::new(),
        attachments,
        has_mailing_list_id: has_list_id(&headers),
        list_unsubscribe: header_values(&headers, "List-Unsubscribe"),
        list_unsubscribe_post: header_values(&headers, "List-Unsubscribe-Post"),
        authentication_results: header_values(&headers, "Authentication-Results"),
        delivery_headers: delivery_headers(&headers),
        dkim_signatures: header_values(&headers, "DKIM-Signature"),
        rfc_message_id,
        in_reply_to,
        references,
    })
}

async fn search(session: &mut Session, query: &str) -> Result<Vec<u32>, ProviderError> {
    let mut uids: Vec<u32> = session
        .uid_search(query)
        .await
        .map_err(imap_error)?
        .into_iter()
        .collect();
    uids.sort_unstable();
    Ok(uids)
}

/// Each call opens one connection and imports up to `limit` messages: new
/// mail in every folder first, then changed flags and deletions among recent
/// mail, then older mail newest first.
pub async fn sync_batch(
    state: &AppState,
    account: Uuid,
    token: &str,
    mut checkpoint: SyncCheckpoint,
    limit: usize,
) -> Result<SyncBatch, ProviderError> {
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(sync_session(&mut session, account, &mut checkpoint, limit)).await;
    logout(session).await;
    let (messages, deleted_ids, has_more) = result?;
    checkpoint.phase = if has_more {
        "full".into()
    } else {
        String::new()
    };
    Ok(SyncBatch {
        messages,
        deleted_ids,
        checkpoint,
        has_more,
    })
}

async fn sync_session(
    session: &mut Session,
    account: Uuid,
    checkpoint: &mut SyncCheckpoint,
    limit: usize,
) -> Result<(Vec<Message>, Vec<String>, bool), ProviderError> {
    let now = Utc::now();
    let mut sync = checkpoint.imap.take().unwrap_or_default();
    if sync.folders.is_empty()
        || sync
            .folders_refreshed_at
            .is_none_or(|at| at < now - Duration::hours(FOLDER_REFRESH_HOURS))
    {
        let discovered = discover_folders(session).await?;
        let mut folders = Vec::with_capacity(discovered.len());
        for (role, name) in discovered {
            let mut folder = sync
                .folders
                .iter()
                .find(|f| f.name == name)
                .cloned()
                .unwrap_or_default();
            folder.name = name;
            folder.role = role;
            folders.push(folder);
        }
        sync.folders = folders;
        sync.folders_refreshed_at = Some(now);
    }
    let mut messages = vec![];
    let mut deleted = vec![];
    let mut budget = limit;
    let check_flags = sync
        .flags_checked_at
        .is_none_or(|at| at < now - Duration::minutes(FLAG_CHECK_INTERVAL));
    let mut has_more = false;

    for folder in &mut sync.folders {
        let mailbox = match session.examine(&folder.name).await {
            Ok(mailbox) => mailbox,
            // A folder deleted in another app is rediscovered on refresh.
            Err(ImapError::No(_)) => continue,
            Err(error) => return Err(imap_error(error)),
        };
        let validity = mailbox.uid_validity.unwrap_or(0);
        if folder.uid_validity != validity {
            // Every UID in the folder changed. Cached copies are replaced.
            deleted.extend(
                folder
                    .recent
                    .iter()
                    .map(|[uid, _]| message_id(folder.uid_validity, *uid, &folder.name)),
            );
            *folder = ImapFolder {
                name: folder.name.clone(),
                role: folder.role.clone(),
                uid_validity: validity,
                ..ImapFolder::default()
            };
        }
        if mailbox.exists == 0 {
            folder.backfill_done = true;
            deleted.extend(
                folder
                    .recent
                    .drain(..)
                    .map(|[uid, _]| message_id(validity, uid, &folder.name)),
            );
            continue;
        }
        // New mail. `n:*` always matches the newest message, so filter it.
        let fresh = folder.last_uid == 0;
        let mut new: Vec<u32> = search(session, &format!("UID {}:*", folder.last_uid + 1))
            .await?
            .into_iter()
            .filter(|uid| *uid > folder.last_uid)
            .collect();
        if budget == 0 {
            has_more |= !new.is_empty();
        } else if !new.is_empty() {
            if fresh {
                // Show the newest mail first; the rest is backfilled.
                new = new.split_off(new.len().saturating_sub(budget));
            } else if new.len() > budget {
                new.truncate(budget);
                has_more = true;
            }
            for fetched in fetch_uids(session, &new).await? {
                messages.push(normalize_fetched(account, folder, &fetched)?);
                remember(folder, fetched.uid, fetched.flags);
            }
            budget = budget.saturating_sub(new.len());
            if let Some(max) = new.iter().max() {
                folder.last_uid = folder.last_uid.max(*max);
            }
            if fresh && let Some(min) = new.iter().min() {
                folder.oldest_uid = Some(*min);
            }
        }
        // Flag changes and deletions among recent mail.
        if check_flags && !folder.recent.is_empty() {
            let known: Vec<u32> = folder.recent.iter().map(|[uid, _]| *uid).collect();
            let current: Vec<(u32, u32)> = session
                .uid_fetch(uid_set(&known), "(UID FLAGS)")
                .await
                .map_err(imap_error)?
                .try_filter_map(|f| async move { Ok(f.uid.map(|uid| (uid, flag_bits(f.flags())))) })
                .try_collect()
                .await
                .map_err(imap_error)?;
            let mut changed = vec![];
            let mut kept = vec![];
            for [uid, bits] in folder.recent.drain(..) {
                match current.iter().find(|(u, _)| *u == uid) {
                    None => deleted.push(message_id(validity, uid, &folder.name)),
                    Some((_, now_bits)) => {
                        if *now_bits != bits {
                            changed.push(uid);
                        }
                        kept.push([uid, *now_bits]);
                    }
                }
            }
            folder.recent = kept;
            changed.truncate(budget.max(5));
            for fetched in fetch_uids(session, &changed).await? {
                messages.push(normalize_fetched(account, folder, &fetched)?);
            }
            budget = budget.saturating_sub(changed.len());
        }
    }
    if check_flags {
        sync.flags_checked_at = Some(now);
    }
    // Older mail, newest first, folder by folder.
    for folder in &mut sync.folders {
        if folder.backfill_done {
            continue;
        }
        let Some(oldest) = folder.oldest_uid else {
            continue;
        };
        if budget == 0 {
            has_more = true;
            break;
        }
        if oldest <= 1 {
            folder.backfill_done = true;
            continue;
        }
        match session.examine(&folder.name).await {
            Ok(mailbox) if mailbox.uid_validity.unwrap_or(0) == folder.uid_validity => {}
            Ok(_) | Err(ImapError::No(_)) => continue,
            Err(error) => return Err(imap_error(error)),
        }
        let mut older = search(session, &format!("UID 1:{}", oldest - 1))
            .await?
            .into_iter()
            .filter(|uid| *uid < oldest)
            .collect::<Vec<_>>();
        if older.is_empty() {
            folder.backfill_done = true;
            continue;
        }
        let remaining = older.len() > budget;
        older = older.split_off(older.len().saturating_sub(budget));
        for fetched in fetch_uids(session, &older).await? {
            messages.push(normalize_fetched(account, folder, &fetched)?);
        }
        budget = budget.saturating_sub(older.len());
        folder.oldest_uid = older.iter().min().copied().or(Some(oldest));
        if remaining {
            has_more = true;
        } else {
            folder.backfill_done = true;
        }
    }
    has_more |= sync
        .folders
        .iter()
        .any(|f| !f.backfill_done && f.oldest_uid.is_some());
    checkpoint.imap = Some(sync);
    Ok((messages, deleted, has_more))
}

/// Check cached messages in one connection: returns the identifiers that
/// still exist and those that are gone. Unparseable identifiers are gone.
pub async fn check_existing(
    state: &AppState,
    token: &str,
    ids: &[String],
) -> Result<(Vec<String>, Vec<String>), ProviderError> {
    if ids.is_empty() {
        return Ok((vec![], vec![]));
    }
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(async {
        let mut present = vec![];
        let mut missing = vec![];
        type FolderIds<'a> = (&'a str, u32, Vec<(u32, &'a String)>);
        let mut by_folder: Vec<FolderIds<'_>> = vec![];
        for id in ids {
            let Ok((validity, uid, folder)) = parse_message_id(id) else {
                missing.push(id.clone());
                continue;
            };
            match by_folder
                .iter_mut()
                .find(|(f, v, _)| *f == folder && *v == validity)
            {
                Some((_, _, uids)) => uids.push((uid, id)),
                None => by_folder.push((folder, validity, vec![(uid, id)])),
            }
        }
        for (folder, validity, uids) in by_folder {
            let found = match session.examine(folder).await {
                Ok(mailbox) if mailbox.uid_validity.unwrap_or(0) == validity => {
                    let set: Vec<u32> = uids.iter().map(|(uid, _)| *uid).collect();
                    search(&mut session, &format!("UID {}", uid_set(&set))).await?
                }
                Ok(_) | Err(ImapError::No(_)) => vec![],
                Err(error) => return Err(imap_error(error)),
            };
            for (uid, id) in uids {
                if found.contains(&uid) {
                    present.push(id.clone());
                } else {
                    missing.push(id.clone());
                }
            }
        }
        Ok((present, missing))
    })
    .await;
    logout(session).await;
    result
}

/// Track the newest imported messages for later flag comparisons.
fn remember(folder: &mut ImapFolder, uid: u32, flags: u32) {
    folder.recent.retain(|[u, _]| *u != uid);
    folder.recent.push([uid, flags]);
    folder.recent.sort_unstable_by_key(|[u, _]| *u);
    let excess = folder.recent.len().saturating_sub(FLAG_WINDOW);
    folder.recent.drain(..excess);
}

async fn role_of(session: &mut Session, folder: &str) -> Result<String, ProviderError> {
    Ok(discover_folders(session)
        .await?
        .into_iter()
        .find(|(_, name)| name == folder)
        .map_or_else(|| "archive".into(), |(role, _)| role))
}

async fn select_message(
    session: &mut Session,
    id: &str,
    writable: bool,
) -> Result<(u32, u32, String), ProviderError> {
    let (validity, uid, folder) = parse_message_id(id)?;
    let mailbox = if writable {
        session.select(folder).await
    } else {
        session.examine(folder).await
    };
    let mailbox = match mailbox {
        Ok(mailbox) => mailbox,
        Err(ImapError::No(_)) => return Err(ProviderError::NotFound),
        Err(error) => return Err(imap_error(error)),
    };
    if mailbox.uid_validity.unwrap_or(0) != validity {
        return Err(ProviderError::NotFound);
    }
    Ok((validity, uid, folder.to_owned()))
}

pub async fn fetch_message(
    state: &AppState,
    account: Uuid,
    token: &str,
    id: &str,
) -> Result<Message, ProviderError> {
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(async {
        let (validity, uid, name) = select_message(&mut session, id, false).await?;
        let fetched = fetch_uids(&mut session, &[uid])
            .await?
            .into_iter()
            .find(|f| f.uid == uid)
            .ok_or(ProviderError::NotFound)?;
        let role = role_of(&mut session, &name).await?;
        let folder = ImapFolder {
            name,
            role,
            uid_validity: validity,
            ..ImapFolder::default()
        };
        normalize_fetched(account, &folder, &fetched)
    })
    .await;
    logout(session).await;
    result
}

pub async fn fetch_raw_message(
    state: &AppState,
    token: &str,
    id: &str,
) -> Result<Zeroizing<Vec<u8>>, ProviderError> {
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(async {
        let (_, uid, _) = select_message(&mut session, id, false).await?;
        let rows: Vec<Vec<u8>> = session
            .uid_fetch(uid.to_string(), "(UID RFC822.SIZE BODY.PEEK[])")
            .await
            .map_err(imap_error)?
            .try_filter_map(|f| async move {
                if f.uid != Some(uid) || f.size.unwrap_or(0) > MAX_FETCH_BYTES {
                    return Ok(None);
                }
                Ok(f.body().map(<[u8]>::to_vec))
            })
            .try_collect()
            .await
            .map_err(imap_error)?;
        rows.into_iter()
            .next()
            .map(Zeroizing::new)
            .ok_or(ProviderError::NotFound)
    })
    .await;
    logout(session).await;
    result
}

pub async fn fetch_attachment(
    state: &AppState,
    token: &str,
    message: &str,
    attachment: &str,
) -> Result<Vec<u8>, ProviderError> {
    let index: usize = attachment.parse().map_err(|_| ProviderError::NotFound)?;
    let raw = fetch_raw_message(state, token, message).await?;
    let parsed = mailparse::parse_mail(&raw).map_err(|_| ProviderError::InvalidResponse)?;
    let mut parts = vec![];
    visit(&parsed, 0, &mut |part| {
        if is_attachment(part) {
            parts.push(part);
        }
    })?;
    parts
        .get(index)
        .ok_or(ProviderError::NotFound)?
        .get_body_raw()
        .map_err(|_| ProviderError::InvalidResponse)
}

pub async fn mutate(
    state: &AppState,
    token: &str,
    id: &str,
    mutation: &Mutation,
) -> Result<Option<String>, ProviderError> {
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(mutate_session(&mut session, id, mutation)).await;
    logout(session).await;
    result
}

async fn mutate_session(
    session: &mut Session,
    id: &str,
    mutation: &Mutation,
) -> Result<Option<String>, ProviderError> {
    let (_, uid, folder) = parse_message_id(id)?;
    // Resolve the destination before selecting the source folder, and note
    // its next UID so the moved copy can be found again.
    let destination = match mutation.mailbox.as_deref() {
        None => None,
        Some(role) => {
            if !ROLES.contains(&role) {
                return Err(ProviderError::Rejected);
            }
            let folders = discover_folders(session).await?;
            let name = match folders.iter().find(|(r, _)| r == role) {
                Some((_, name)) => name.clone(),
                None if role == "archive" => {
                    session.create("Archive").await.map_err(imap_error)?;
                    "Archive".into()
                }
                None => return Err(ProviderError::Rejected),
            };
            if name == folder {
                None
            } else {
                let mailbox = session.examine(&name).await.map_err(imap_error)?;
                Some((
                    name,
                    mailbox.uid_next.unwrap_or(1),
                    mailbox.uid_validity.unwrap_or(0),
                ))
            }
        }
    };
    select_message(session, id, true).await?;
    let header: Vec<Option<String>> = session
        .uid_fetch(
            uid.to_string(),
            "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])",
        )
        .await
        .map_err(imap_error)?
        .try_filter_map(|f| async move {
            if f.uid != Some(uid) {
                return Ok(None);
            }
            let value = f
                .header()
                .and_then(|h| mailparse::parse_headers(h).ok())
                .and_then(|(headers, _)| headers.get_first_value("Message-ID"))
                .and_then(|v| message_ids(&v).into_iter().next());
            Ok(Some(value))
        })
        .try_collect()
        .await
        .map_err(imap_error)?;
    let Some(rfc_id) = header.into_iter().next() else {
        return Err(ProviderError::NotFound);
    };
    for (value, flag) in [
        (mutation.is_read, "\\Seen"),
        (mutation.is_starred, "\\Flagged"),
    ] {
        if let Some(on) = value {
            let query = format!("{}FLAGS.SILENT ({flag})", if on { "+" } else { "-" });
            let _: Vec<_> = session
                .uid_store(uid.to_string(), query)
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?;
        }
    }
    let Some((name, next_uid, validity)) = destination else {
        return Ok(None);
    };
    let capabilities = session.capabilities().await.map_err(imap_error)?;
    if capabilities.has_str("MOVE") {
        session
            .uid_mv(uid.to_string(), &name)
            .await
            .map_err(imap_error)?;
    } else {
        session
            .uid_copy(uid.to_string(), &name)
            .await
            .map_err(imap_error)?;
        let _: Vec<_> = session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(imap_error)?
            .try_collect()
            .await
            .map_err(imap_error)?;
        // Only UIDPLUS can expunge this message alone; never expunge others.
        if capabilities.has_str("UIDPLUS") {
            let _: Vec<_> = session
                .uid_expunge(uid.to_string())
                .await
                .map_err(imap_error)?
                .try_collect()
                .await
                .map_err(imap_error)?;
        }
    }
    session.examine(&name).await.map_err(imap_error)?;
    let mut query = format!("UID {next_uid}:*");
    if let Some(rfc_id) = &rfc_id {
        query.push_str(&format!(" HEADER Message-ID {}", quoted(rfc_id)?));
    }
    let moved = search(session, &query)
        .await?
        .into_iter()
        .filter(|u| *u >= next_uid)
        .min()
        .ok_or(ProviderError::Unavailable)?;
    Ok(Some(message_id(validity, moved, &name)))
}

/// Search the synchronized folders other than Trash and Junk. The cursor is
/// an offset into the combined result list.
pub async fn fetch_page(
    state: &AppState,
    account: Uuid,
    token: &str,
    query: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<MessagePage, ProviderError> {
    let offset: usize = cursor
        .map(|c| c.parse().map_err(|_| ProviderError::Rejected))
        .transpose()?
        .unwrap_or(0);
    let criteria = match query.map(str::trim).filter(|q| !q.is_empty()) {
        Some(q) => format!("TEXT {}", quoted(q)?),
        None => "ALL".into(),
    };
    let server = MailServer::from_token(token)?;
    let mut session = connect(state, &server).await?;
    let result = timed(async {
        let folders = discover_folders(&mut session).await?;
        let mut hits: Vec<(usize, u32)> = vec![];
        for (index, (role, name)) in folders.iter().enumerate() {
            if role == "trash" || role == "junk" {
                continue;
            }
            if session.examine(name).await.is_err() {
                continue;
            }
            let mut uids = search(&mut session, &criteria).await?;
            uids.reverse();
            hits.extend(uids.into_iter().map(|uid| (index, uid)));
        }
        let end = (offset + limit).min(hits.len());
        let page = hits.get(offset..end).unwrap_or_default().to_vec();
        let mut messages = vec![];
        for (index, (role, name)) in folders.iter().enumerate() {
            let uids: Vec<u32> = page
                .iter()
                .filter(|(i, _)| *i == index)
                .map(|(_, uid)| *uid)
                .collect();
            if uids.is_empty() {
                continue;
            }
            let mailbox = session.examine(name).await.map_err(imap_error)?;
            let folder = ImapFolder {
                name: name.clone(),
                role: role.clone(),
                uid_validity: mailbox.uid_validity.unwrap_or(0),
                ..ImapFolder::default()
            };
            for fetched in fetch_uids(&mut session, &uids).await? {
                messages.push(normalize_fetched(account, &folder, &fetched)?);
            }
        }
        messages.sort_by(|a, b| b.sent_at.cmp(&a.sent_at).then_with(|| b.id.cmp(&a.id)));
        let next_cursor = (end < hits.len()).then(|| end.to_string());
        Ok(MessagePage {
            has_more: next_cursor.is_some(),
            next_cursor,
            messages,
        })
    })
    .await;
    logout(session).await;
    result
}

async fn smtp_transport(
    state: &AppState,
    server: &MailServer,
) -> Result<lettre::AsyncSmtpTransport<lettre::Tokio1Executor>, ProviderError> {
    use lettre::transport::smtp::{
        AsyncSmtpTransport, authentication::Credentials as SmtpCredentials, extension::ClientId,
    };
    // Checked here; lettre resolves the name again when it connects. The
    // required certificate for this host name still bounds where mail goes.
    resolve(state, &server.smtp_host, server.smtp_port).await?;
    let builder = match server.smtp_security {
        SmtpSecurity::Tls => AsyncSmtpTransport::<lettre::Tokio1Executor>::relay(&server.smtp_host),
        SmtpSecurity::Starttls => {
            AsyncSmtpTransport::<lettre::Tokio1Executor>::starttls_relay(&server.smtp_host)
        }
    }
    .map_err(|_| ProviderError::Rejected)?;
    let hello = state
        .config
        .public_base_url
        .host_str()
        .filter(|h| valid_host(h))
        .unwrap_or("postmere.invalid")
        .to_owned();
    Ok(builder
        .port(server.smtp_port)
        .credentials(SmtpCredentials::new(
            server.smtp_username.clone(),
            server.password.clone(),
        ))
        .hello_name(ClientId::Domain(hello))
        .timeout(Some(TIMEOUT))
        .build())
}

fn smtp_error(error: &lettre::transport::smtp::Error) -> ProviderError {
    if error
        .status()
        .is_some_and(|code| code.to_string().starts_with("535"))
    {
        ProviderError::Unauthorized
    } else if error.is_permanent() || error.is_transient() {
        ProviderError::Rejected
    } else {
        ProviderError::Unavailable
    }
}

/// Sends through SMTP, then saves a copy in Sent unless the server already
/// filed one. A failure after the message is handed over is ambiguous.
pub async fn send(
    state: &AppState,
    token: &str,
    from: &str,
    outgoing: &Outgoing,
) -> Result<Option<String>, ProviderError> {
    let server = MailServer::from_token(token)?;
    let recipients = outgoing
        .to
        .iter()
        .chain(&outgoing.cc)
        .chain(&outgoing.bcc)
        .map(|a| {
            a.email
                .parse::<lettre::Address>()
                .map_err(|_| ProviderError::Rejected)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let sender = from
        .parse::<lettre::Address>()
        .map_err(|_| ProviderError::Rejected)?;
    let envelope = lettre::address::Envelope::new(Some(sender), recipients)
        .map_err(|_| ProviderError::Rejected)?;
    // Blind copies travel in the envelope only; the saved copy keeps them.
    let mut wire = outgoing.clone();
    wire.bcc.clear();
    let wire = build_mime(from, &wire)?;
    let saved = build_mime(from, outgoing)?;
    let transport = smtp_transport(state, &server).await?;
    // Connection and sign-in problems surface before anything is sent.
    match timed(async {
        transport
            .test_connection()
            .await
            .map_err(|error| smtp_error(&error))
    })
    .await
    {
        Ok(true) => {}
        Ok(false) | Err(ProviderError::Unavailable) => return Err(ProviderError::Rejected),
        Err(error) => return Err(error),
    }
    use lettre::AsyncTransport;
    match tokio::time::timeout(TIMEOUT * 2, transport.send_raw(&envelope, &wire)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) if error.is_permanent() || error.is_transient() => {
            return Err(smtp_error(&error));
        }
        _ => return Err(ProviderError::Ambiguous),
    }
    let message_id = format!("<{}@postmere.local>", outgoing.client_id);
    if let Err(error) = save_sent_copy(state, &server, &saved, &message_id).await {
        tracing::warn!(event = "imap_sent_copy", reason = ?error, "sent copy not saved");
    }
    Ok(None)
}

async fn save_sent_copy(
    state: &AppState,
    server: &MailServer,
    mime: &[u8],
    message_id: &str,
) -> Result<(), ProviderError> {
    // Some servers, including iCloud, may file submitted mail in Sent.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let mut session = connect(state, server).await?;
    let result = timed(async {
        let folders = discover_folders(&mut session).await?;
        let Some((_, sent)) = folders.into_iter().find(|(role, _)| role == "sent") else {
            return Ok(());
        };
        session.examine(&sent).await.map_err(imap_error)?;
        let existing = search(
            &mut session,
            &format!("HEADER Message-ID {}", quoted(message_id)?),
        )
        .await?;
        if existing.is_empty() {
            session
                .append(&sent, Some("(\\Seen)"), None, mime)
                .await
                .map_err(imap_error)?;
        }
        Ok(())
    })
    .await;
    logout(session).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_round_trip_folders_with_separators() {
        let id = message_id(7, 42, "Archive/2026: Q4");
        assert_eq!(parse_message_id(&id).unwrap(), (7, 42, "Archive/2026: Q4"));
        assert!(parse_message_id("7:0:INBOX").is_err());
        assert!(parse_message_id("x:1:INBOX").is_err());
        assert!(parse_message_id("1:2:").is_err());
    }

    #[test]
    fn uid_sets_compress_runs() {
        assert_eq!(uid_set(&[9, 4, 5, 6, 7, 12, 4]), "4:7,9,12");
        assert_eq!(uid_set(&[1]), "1");
    }

    #[test]
    fn roles_prefer_special_use_and_fall_back_to_names() {
        assert_eq!(role_for("INBOX", &[]), Some("inbox"));
        assert_eq!(role_for("Sent Messages", &[]), Some("sent"));
        assert_eq!(role_for("Deleted Messages", &[]), Some("trash"));
        assert_eq!(role_for("INBOX.Junk", &[]), Some("junk"));
        assert_eq!(
            role_for("Papierkorb", &[NameAttribute::Trash]),
            Some("trash")
        );
        assert_eq!(role_for("Projects", &[]), None);
    }

    #[test]
    fn private_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!public_address(ip.parse().unwrap()), "{ip}");
        }
        assert!(public_address("17.57.152.5".parse().unwrap()));
    }

    #[test]
    fn icloud_offers_the_address_name_for_its_own_domains() {
        let input = PasswordSignIn {
            email: "Someone@iCloud.com".into(),
            password: "abcd-efgh-ijkl-mnop".into(),
            ..PasswordSignIn::default()
        };
        let candidates = sign_in_candidates(Provider::Icloud, &input).unwrap();
        let names: Vec<_> = candidates
            .iter()
            .map(|c| c.imap_username.as_str())
            .collect();
        assert_eq!(names, ["someone@icloud.com", "someone"]);
        assert!(
            candidates
                .iter()
                .all(|c| c.smtp_username == "someone@icloud.com")
        );
        let custom = PasswordSignIn {
            email: "me@example.com".into(),
            ..input
        };
        assert_eq!(
            sign_in_candidates(Provider::Icloud, &custom).unwrap().len(),
            1
        );
    }

    #[test]
    fn other_servers_require_valid_hosts_and_infer_smtp_security() {
        let mut input = PasswordSignIn {
            email: "me@example.com".into(),
            password: "secret".into(),
            imap_host: Some("imap.example.com".into()),
            smtp_host: Some("smtp.example.com".into()),
            smtp_port: Some(465),
            ..PasswordSignIn::default()
        };
        let server = sign_in_candidates(Provider::Imap, &input)
            .unwrap()
            .remove(0);
        assert_eq!(
            (server.imap_port, server.smtp_security),
            (993, SmtpSecurity::Tls)
        );
        input.imap_host = Some("imap.example.com\r\nX".into());
        assert!(sign_in_candidates(Provider::Imap, &input).is_err());
        input.imap_host = None;
        assert!(sign_in_candidates(Provider::Imap, &input).is_err());
    }

    #[test]
    fn raw_messages_normalize_bodies_attachments_threads_and_flags() {
        let account = Uuid::new_v4();
        let raw = concat!(
            "From: =?UTF-8?B?w4l2YQ==?= <eva@example.com>\r\n",
            "To: me@example.com\r\n",
            "Subject: =?UTF-8?Q?Caf=C3=A9_plans?=\r\n",
            "Date: Tue, 24 Nov 2026 10:00:00 +0000\r\n",
            "Message-ID: <reply@example.com>\r\n",
            "In-Reply-To: <root@example.com>\r\n",
            "References: <root@example.com>\r\n",
            "List-Unsubscribe: <https://example.com/u>\r\n",
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee you there.\r\n",
            "--b\r\nContent-Type: application/pdf; name=menu.pdf\r\n",
            "Content-Disposition: attachment; filename=menu.pdf\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n--b--\r\n"
        );
        let message =
            normalize_raw(account, "1:5:INBOX", raw.as_bytes(), SEEN, None, "inbox").unwrap();
        assert_eq!(message.subject, "Café plans");
        assert_eq!(message.from.name.as_deref(), Some("Éva"));
        assert_eq!(message.text_body.trim(), "See you there.");
        assert!(message.is_read && !message.is_starred);
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].filename, "menu.pdf");
        assert_eq!(
            message.attachments[0].provider_attachment_id.as_deref(),
            Some("0")
        );
        assert_eq!(message.list_unsubscribe, ["<https://example.com/u>"]);
        assert_eq!(
            message.provider_thread_id,
            thread_id(Some("<root@example.com>"), "")
        );
        assert_eq!(message.sent_at.to_rfc3339(), "2026-11-24T10:00:00+00:00");
    }
}
