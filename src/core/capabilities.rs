use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaResource {
    /// Provider-reported quota units. IMAP commonly reports STORAGE in KiB;
    /// the unit is intentionally preserved rather than guessed or converted.
    pub used: u64,
    pub limit: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceEntry {
    pub prefix: String,
    pub delimiter: Option<char>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceInfo {
    pub personal: Vec<NamespaceEntry>,
    pub shared: Vec<NamespaceEntry>,
    pub other_users: Vec<NamespaceEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub values: BTreeSet<String>,
    pub inventory_complete: bool,
    pub mailbox_count: usize,
    pub special_use_mailboxes: usize,
    /// Whether a usable QUOTA response was observed for one of the quota roots
    /// returned for INBOX. This does not establish account-wide headroom.
    pub quota_observed: bool,
    pub quota_exceeded: bool,
    pub quota_resources: BTreeMap<String, QuotaResource>,
    /// RFC 7889 APPENDLIMIT, in octets, when the server advertises it.
    pub append_limit_bytes: Option<u64>,
    pub namespace: Option<NamespaceInfo>,
    /// Message count observed by the readiness probe, before any transfer.
    pub message_census: MessageCensus,
    /// The address the probe actually connected to. Advisory only: unrelated
    /// mailboxes routinely share a server address.
    pub peer_address: Option<std::net::IpAddr>,
}

/// Messages (and, when the server reports RFC 8438 `STATUS SIZE`, bytes)
/// summed over an account's selectable folders. A message held in several
/// folders counts once per folder, as message-level verification counts it.
/// `messages` is `None` unless every folder was counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageCensus {
    pub messages: Option<u64>,
    pub bytes: Option<u64>,
    pub folders_counted: usize,
    /// Why the count is missing; `None` with no count means not attempted.
    pub incomplete_reason: Option<String>,
    /// Messages larger than the body-content verification bound, when body
    /// verification was requested: they cannot be content-hashed, so the
    /// operator learns it before the transfer rather than after.
    pub oversized: OversizedCount,
    /// INBOX `UIDVALIDITY`, `UIDNEXT` and `MESSAGES`, when the server
    /// reported them. Two connections reporting the same non-empty INBOX
    /// identity are almost certainly the same mailbox.
    pub inbox_identity: Option<InboxIdentity>,
}

/// What a server reports about one account's INBOX that a copy elsewhere
/// would not share: a server assigns UIDVALIDITY per mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboxIdentity {
    pub uid_validity: u64,
    pub uid_next: u64,
    pub messages: u64,
}

/// Messages above the per-message body-hash bound, as the census found them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OversizedCount {
    /// Body verification was not requested, so nothing was searched.
    #[default]
    NotChecked,
    /// Every folder was searched.
    Counted(u64),
    /// The search did not finish; the reason says why.
    Unknown(String),
}

impl ServerCapabilities {
    #[cfg(test)]
    pub fn parse(response: &str) -> Self {
        Self::parse_with_inventory(response, "")
    }

    #[cfg(test)]
    pub fn parse_with_inventory(capability_response: &str, list_response: &str) -> Self {
        let (mailbox_count, special_use_mailboxes) = list_response
            .lines()
            .filter(|line| is_untagged_list_record(line))
            .fold((0, 0), |(mailbox_count, special_use_mailboxes), line| {
                let special_use = [
                    r"\ALL",
                    r"\ARCHIVE",
                    r"\DRAFTS",
                    r"\FLAGGED",
                    r"\JUNK",
                    r"\SENT",
                    r"\TRASH",
                ]
                .iter()
                .any(|attribute| crate::imap_protocol::list_has_attribute(line, attribute));
                (
                    mailbox_count + 1,
                    special_use_mailboxes + usize::from(special_use),
                )
            });
        Self::from_inventory_summary(capability_response, mailbox_count, special_use_mailboxes)
    }

    /// Build the capability model from a streaming LIST summary. The probe
    /// must not retain an entire folder inventory just to calculate these
    /// bounded facts.
    pub fn from_inventory_summary(
        capability_response: &str,
        mailbox_count: usize,
        special_use_mailboxes: usize,
    ) -> Self {
        let mut values = BTreeSet::new();
        let mut append_limit_bytes = None;
        for line in capability_response.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() == Some("*")
                && fields
                    .next()
                    .is_some_and(|keyword| crate::imap_protocol::atom_eq(keyword, "CAPABILITY"))
            {
                for token in fields {
                    let token = token.to_ascii_uppercase();
                    if let Some(limit) = token.strip_prefix("APPENDLIMIT=") {
                        append_limit_bytes = limit.parse::<u64>().ok();
                    }
                    values.insert(token);
                }
            }
        }
        Self {
            values,
            inventory_complete: mailbox_count > 0,
            mailbox_count,
            special_use_mailboxes,
            quota_observed: false,
            quota_exceeded: false,
            quota_resources: BTreeMap::new(),
            append_limit_bytes,
            namespace: None,
            message_census: MessageCensus::default(),
            peer_address: None,
        }
    }

    pub fn record_quota_response(&mut self, response: &str) {
        for line in response.lines() {
            let tokens = line.split_whitespace().collect::<Vec<_>>();
            if !crate::imap_protocol::is_untagged_response(line, "QUOTA") {
                continue;
            }
            let mut saw_valid_resource = false;
            let mut index = 2;
            while index + 2 < tokens.len() {
                let resource = tokens[index]
                    .trim_matches(['(', ')', '\r'])
                    .to_ascii_uppercase();
                if matches!(resource.as_str(), "STORAGE" | "MESSAGE" | "MESSAGES") {
                    let usage = tokens[index + 1].parse::<u64>();
                    let limit = tokens[index + 2]
                        .trim_matches(['(', ')', '\r'])
                        .parse::<u64>();
                    if let (Ok(usage), Ok(limit)) = (usage, limit) {
                        saw_valid_resource = true;
                        self.quota_resources
                            .insert(resource.clone(), QuotaResource { used: usage, limit });
                        if limit > 0 && usage >= limit {
                            self.quota_exceeded = true;
                        }
                    }
                    index += 3;
                } else {
                    index += 1;
                }
            }
            self.quota_observed |= saw_valid_resource;
        }
    }

    pub fn supports(&self, capability: &str) -> bool {
        self.values.contains(&capability.to_ascii_uppercase())
    }

    pub fn detected_capabilities(&self) -> Vec<&'static str> {
        let mut capabilities = vec!["UID support advertised"];
        if self.supports("QRESYNC") {
            capabilities.push("QRESYNC advertised");
        } else if self.supports("CONDSTORE") {
            capabilities.push("CONDSTORE advertised");
        }
        if self.supports("SPECIAL-USE") {
            capabilities.push("SPECIAL-USE advertised");
        }
        if self.supports("UIDPLUS") {
            capabilities.push("UIDPLUS advertised");
        }
        capabilities
    }
}

#[cfg(test)]
fn is_untagged_list_record(line: &str) -> bool {
    crate::imap_protocol::is_untagged_response(line, "LIST")
}
