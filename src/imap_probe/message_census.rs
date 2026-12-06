//! Pre-migration message census: per-folder `STATUS` counts summed for one
//! account, so verification capacity is visible before anything transfers.
//!
//! The census counts a message once per folder that holds it, exactly as
//! message-level verification fetches and counts records. It is bounded in
//! folders and time and reports itself incomplete rather than guessing.

use super::{
    MessageFetchBudget, imap_quote,
    literal_framing::{split_responses, tagged_completion},
    protocol::{read_imap_tagged_bytes_with_budget, write_imap_command},
};
use crate::core::{InboxIdentity, MessageCensus, OversizedCount};
use std::{
    io::{Read, Write},
    time::{Duration, Instant},
};

/// Accounts with more selectable folders than this are not counted; the
/// readiness probe must stay quick, and the operator is told why.
pub(super) const MAX_CENSUS_FOLDERS: usize = 5_000;
/// Time the census may add to the readiness probe.
pub(super) const CENSUS_TIME_BUDGET: Duration = Duration::from_secs(30);
/// One STATUS response is one short line; anything larger is not one.
const MAX_STATUS_RESPONSE_BYTES: usize = 64 * 1024;
/// An EXAMINE reply is a handful of untagged lines.
const MAX_EXAMINE_RESPONSE_BYTES: usize = 1024 * 1024;
/// A SEARCH reply lists one UID per oversized message; this allows hundreds
/// of thousands, far more than any real folder holds above the bound.
const MAX_SEARCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Count messages (and bytes, when `with_size`) across `folders`, and,
/// when `oversized_bound` is given, the messages larger than it. Protocol
/// rejections and unparseable replies leave the census incomplete; I/O and
/// probe-budget failures are returned as errors because the session can no
/// longer be trusted for further commands.
pub(super) fn count_account_messages<S: Read + Write>(
    stream: &mut S,
    host: &str,
    folders: &[&str],
    with_size: bool,
    oversized_bound: Option<u64>,
    budget: &MessageFetchBudget<'_>,
    deadline: Instant,
) -> Result<MessageCensus, String> {
    let mut inbox_identity = None;
    let incomplete = |folders_counted, reason: String, inbox_identity| MessageCensus {
        messages: None,
        bytes: None,
        folders_counted,
        incomplete_reason: Some(reason),
        oversized: OversizedCount::NotChecked,
        inbox_identity,
    };
    if folders.len() > MAX_CENSUS_FOLDERS {
        return Ok(incomplete(
            0,
            format!(
                "{} selectable folders exceed the {MAX_CENSUS_FOLDERS}-folder census limit",
                folders.len()
            ),
            inbox_identity,
        ));
    }
    let attributes = if with_size {
        "(MESSAGES SIZE)"
    } else {
        "(MESSAGES)"
    };
    let mut buffer = [0; 4096];
    let mut messages = 0_u64;
    let mut bytes = with_size.then_some(0_u64);
    let mut nonempty = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        budget.check()?;
        if Instant::now() >= deadline {
            return Ok(incomplete(
                index,
                format!(
                    "counted {index} of {} folders before the {}-second census time limit",
                    folders.len(),
                    CENSUS_TIME_BUDGET.as_secs()
                ),
                inbox_identity,
            ));
        }
        let Ok(quoted) = imap_quote(folder) else {
            return Ok(incomplete(
                index,
                "a folder name cannot be sent as a quoted STATUS argument".into(),
                inbox_identity,
            ));
        };
        let tag = format!("c{:05}", index + 1);
        // INBOX also reports its identity, so preflight can tell whether two
        // differently named servers lead to the same mailbox.
        let inbox = folder.eq_ignore_ascii_case("INBOX");
        let attributes = if inbox {
            format!("{} UIDVALIDITY UIDNEXT)", attributes.trim_end_matches(')'))
        } else {
            attributes.to_owned()
        };
        write_imap_command(
            stream,
            format!("{tag} STATUS {quoted} {attributes}\r\n").as_bytes(),
            Some(budget),
            &format!("{host}: could not write STATUS"),
        )?;
        let response = read_imap_tagged_bytes_with_budget(
            stream,
            &tag,
            &mut buffer,
            MAX_STATUS_RESPONSE_BYTES,
            budget,
        )
        .map_err(|error| format!("{host}: message census failed: {error}"))?;
        let status = match parse_status_attributes(&response, &tag, folder) {
            Ok(status) => status,
            Err(reason) => return Ok(incomplete(index, reason, inbox_identity)),
        };
        let (folder_messages, folder_bytes) = (status.messages, status.size);
        if inbox
            && let (Some(uid_validity), Some(uid_next)) = (status.uid_validity, status.uid_next)
        {
            inbox_identity = Some(InboxIdentity {
                uid_validity,
                uid_next,
                messages: folder_messages,
            });
        }
        messages = messages.saturating_add(folder_messages);
        if folder_messages > 0 {
            nonempty.push(*folder);
        }
        bytes = match (bytes, folder_bytes) {
            (Some(total), Some(size)) => Some(total.saturating_add(size)),
            _ => None,
        };
    }
    let oversized = match oversized_bound {
        None => OversizedCount::NotChecked,
        Some(bound) => count_oversized(stream, host, &nonempty, bound, budget, deadline)?,
    };
    Ok(MessageCensus {
        messages: Some(messages),
        bytes,
        folders_counted: folders.len(),
        incomplete_reason: None,
        oversized,
        inbox_identity,
    })
}

/// Count messages larger than `bound` with a read-only `EXAMINE` and
/// `UID SEARCH LARGER` per folder. Only the count is kept.
fn count_oversized<S: Read + Write>(
    stream: &mut S,
    host: &str,
    folders: &[&str],
    bound: u64,
    budget: &MessageFetchBudget<'_>,
    deadline: Instant,
) -> Result<OversizedCount, String> {
    let mut buffer = [0; 4096];
    let mut oversized = 0_u64;
    for (index, folder) in folders.iter().enumerate() {
        budget.check()?;
        if Instant::now() >= deadline {
            return Ok(OversizedCount::Unknown(format!(
                "searched {index} of {} folders before the census time limit",
                folders.len()
            )));
        }
        let Ok(quoted) = imap_quote(folder) else {
            return Ok(OversizedCount::Unknown(
                "a folder name cannot be sent as a quoted argument".into(),
            ));
        };
        let examine = format!("o{:05}", 2 * index + 1);
        write_imap_command(
            stream,
            format!("{examine} EXAMINE {quoted}\r\n").as_bytes(),
            Some(budget),
            &format!("{host}: could not write EXAMINE"),
        )?;
        let response = read_imap_tagged_bytes_with_budget(
            stream,
            &examine,
            &mut buffer,
            MAX_EXAMINE_RESPONSE_BYTES,
            budget,
        )
        .map_err(|error| format!("{host}: oversized-message search failed: {error}"))?;
        if !command_ok(&response, &examine) {
            return Ok(OversizedCount::Unknown("the server refused EXAMINE".into()));
        }
        let search = format!("o{:05}", 2 * index + 2);
        write_imap_command(
            stream,
            format!("{search} UID SEARCH LARGER {bound}\r\n").as_bytes(),
            Some(budget),
            &format!("{host}: could not write SEARCH"),
        )?;
        let response = read_imap_tagged_bytes_with_budget(
            stream,
            &search,
            &mut buffer,
            MAX_SEARCH_RESPONSE_BYTES,
            budget,
        )
        .map_err(|error| format!("{host}: oversized-message search failed: {error}"))?;
        match parse_search_count(&response, &search) {
            Ok(count) => oversized = oversized.saturating_add(count),
            Err(reason) => return Ok(OversizedCount::Unknown(reason)),
        }
    }
    Ok(OversizedCount::Counted(oversized))
}

fn command_ok(response: &[u8], tag: &str) -> bool {
    tagged_completion(response, tag).is_some_and(|completion| {
        completion
            .split(|byte| *byte == b' ')
            .nth(1)
            .is_some_and(|status| status.eq_ignore_ascii_case(b"OK"))
    })
}

/// The number of UIDs in the untagged `SEARCH` responses of one exchange.
pub(super) fn parse_search_count(response: &[u8], tag: &str) -> Result<u64, String> {
    if !command_ok(response, tag) {
        return Err("the server refused SEARCH LARGER".into());
    }
    let mut count = 0_u64;
    let mut answered = false;
    for line in response.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(rest) = line
            .get(..9)
            .filter(|prefix| prefix.eq_ignore_ascii_case(b"* SEARCH "))
            .map(|_| &line[9..])
            .or_else(|| line.eq_ignore_ascii_case(b"* SEARCH").then_some(&b""[..]))
        else {
            continue;
        };
        answered = true;
        for token in rest
            .split(|byte| *byte == b' ')
            .filter(|token| !token.is_empty())
        {
            if !token.iter().all(u8::is_ascii_digit) {
                return Err("SEARCH reply carried a non-numeric UID".into());
            }
            count += 1;
        }
    }
    answered
        .then_some(count)
        .ok_or_else(|| "SEARCH reply carried no SEARCH response".into())
}

/// Parse one tagged STATUS exchange into (MESSAGES, SIZE). The status
/// attribute list is the last parenthesized group of the untagged response,
/// after the mailbox name, so a name that itself contains parentheses (or is
/// sent as a literal) cannot supply the counts.
#[cfg(test)]
pub(super) fn parse_status_response(
    response: &[u8],
    tag: &str,
    expected_mailbox: &str,
) -> Result<(u64, Option<u64>), String> {
    parse_status_attributes(response, tag, expected_mailbox)
        .map(|status| (status.messages, status.size))
}

/// The STATUS attributes the census reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusAttributes {
    pub(super) messages: u64,
    pub(super) size: Option<u64>,
    pub(super) uid_validity: Option<u64>,
    pub(super) uid_next: Option<u64>,
}

/// Parse one tagged STATUS exchange; see `parse_status_response`.
pub(super) fn parse_status_attributes(
    response: &[u8],
    tag: &str,
    expected_mailbox: &str,
) -> Result<StatusAttributes, String> {
    let completion =
        tagged_completion(response, tag).ok_or("STATUS reply has no tagged completion")?;
    let status = completion
        .get(tag.len() + 1..)
        .and_then(|rest| rest.split(|byte| *byte == b' ').next())
        .unwrap_or_default();
    if !status.eq_ignore_ascii_case(b"OK") {
        return Err(format!(
            "the server refused STATUS: {}",
            String::from_utf8_lossy(completion)
                .chars()
                .filter(|character| !character.is_control())
                .take(200)
                .collect::<String>()
        ));
    }
    let mut counts = None;
    for frame in split_responses(response) {
        let frame = frame?;
        let Some(first) = frame.protocol.first() else {
            continue;
        };
        if !first
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"* STATUS "))
        {
            continue;
        }
        if counts.is_some() {
            return Err("STATUS reply carried more than one STATUS response".into());
        }
        validate_status_mailbox(&frame, expected_mailbox)?;
        let last = frame.protocol.last().copied().unwrap_or_default();
        let last = std::str::from_utf8(last).map_err(|_| "STATUS reply is not valid UTF-8")?;
        let list = last
            .trim_end()
            .strip_suffix(')')
            .and_then(|body| body.rfind('(').map(|open| &body[open + 1..]))
            .ok_or("STATUS reply has no attribute list")?;
        let mut messages = None;
        let mut size = None;
        let mut uid_validity = None;
        let mut uid_next = None;
        let mut items = list.split_whitespace();
        while let Some(name) = items.next() {
            let value = items
                .next()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or("STATUS attribute has no numeric value")?;
            if name.eq_ignore_ascii_case("MESSAGES") {
                messages = Some(value);
            } else if name.eq_ignore_ascii_case("SIZE") {
                size = Some(value);
            } else if name.eq_ignore_ascii_case("UIDVALIDITY") {
                uid_validity = Some(value);
            } else if name.eq_ignore_ascii_case("UIDNEXT") {
                uid_next = Some(value);
            }
        }
        counts = Some(StatusAttributes {
            messages: messages.ok_or("STATUS reply omitted MESSAGES")?,
            size,
            uid_validity,
            uid_next,
        });
    }
    counts.ok_or_else(|| "STATUS reply carried no STATUS response".into())
}

fn validate_status_mailbox(
    frame: &super::literal_framing::ResponseFrame<'_>,
    expected: &str,
) -> Result<(), String> {
    let first = frame
        .protocol
        .first()
        .and_then(|line| line.get(9..))
        .ok_or("STATUS reply omitted its mailbox name")?;
    let (actual, trailing) = if first.first() == Some(&b'"') {
        let mut value = Vec::new();
        let mut index = 1;
        let mut closed = false;
        while index < first.len() {
            match first[index] {
                b'\\' => {
                    index += 1;
                    let escaped = *first
                        .get(index)
                        .ok_or("STATUS reply had an incomplete quoted mailbox name")?;
                    if !matches!(escaped, b'\\' | b'"') {
                        return Err("STATUS reply had an invalid quoted mailbox name".into());
                    }
                    value.push(escaped);
                    index += 1;
                }
                b'"' => {
                    closed = true;
                    index += 1;
                    break;
                }
                byte if byte.is_ascii_control() => {
                    return Err("STATUS reply mailbox name contained a control byte".into());
                }
                byte => {
                    value.push(byte);
                    index += 1;
                }
            }
        }
        if !closed {
            return Err("STATUS reply had an unterminated quoted mailbox name".into());
        }
        (value, &first[index..])
    } else if let Some(literal) = status_mailbox_literal(first, frame.literals.first().copied()) {
        if frame.literals.len() != 1 || frame.protocol.len() < 2 {
            return Err("STATUS reply had malformed mailbox literal framing".into());
        }
        (literal.to_vec(), frame.protocol[1])
    } else {
        let end = first
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or("STATUS reply omitted its attribute list")?;
        (first[..end].to_vec(), &first[end..])
    };
    let _ = trailing
        .strip_prefix(b" ")
        .ok_or("STATUS reply had malformed mailbox and attribute spacing")?;
    let matches = if expected.eq_ignore_ascii_case("INBOX") {
        actual.eq_ignore_ascii_case(b"INBOX")
    } else {
        actual.as_slice() == expected.as_bytes()
    };
    if !matches {
        return Err("STATUS reply named a different mailbox than the one requested".into());
    }
    Ok(())
}

fn status_mailbox_literal<'a>(line: &[u8], literal: Option<&'a [u8]>) -> Option<&'a [u8]> {
    let literal = literal?;
    let close = line.len().checked_sub(1)?;
    if line.get(close) != Some(&b'}') {
        return None;
    }
    let open = line[..close].iter().rposition(|byte| *byte == b'{')?;
    // `line` is the STATUS payload after the `* STATUS ` prefix has already
    // been removed, so a mailbox-name literal can begin at offset zero.
    if open > 0 && line[open - 1] != b' ' {
        return None;
    }
    let header = &line[open + 1..close];
    let digits = header.strip_suffix(b"+").unwrap_or(header);
    (!digits.is_empty() && digits.iter().all(u8::is_ascii_digit)).then_some(literal)
}

#[cfg(test)]
mod tests {
    use super::{count_account_messages, parse_status_attributes, parse_status_response};

    #[test]
    fn inbox_status_reports_its_identity() {
        let status = parse_status_attributes(
            b"* STATUS INBOX (MESSAGES 12 UIDVALIDITY 1700000000 UIDNEXT 99)\r\nc00001 OK\r\n",
            "c00001",
            "INBOX",
        )
        .unwrap();
        assert_eq!(status.messages, 12);
        assert_eq!(status.uid_validity, Some(1_700_000_000));
        assert_eq!(status.uid_next, Some(99));
    }
    use std::{
        io::{Cursor, Read, Write},
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    #[test]
    fn status_counts_come_from_the_trailing_attribute_list() {
        assert_eq!(
            parse_status_response(
                b"* STATUS \"Archive (MESSAGES 1)\" (MESSAGES 42 SIZE 9000)\r\nc00001 OK done\r\n",
                "c00001",
                "Archive (MESSAGES 1)",
            ),
            Ok((42, Some(9000)))
        );
        assert_eq!(
            parse_status_response(
                b"* STATUS {7}\r\nArchive (MESSAGES 7)\r\nc00002 OK\r\n",
                "c00002",
                "Archive"
            ),
            Ok((7, None))
        );
        assert_eq!(
            parse_status_response(
                b"* status INBOX (messages 3)\r\nc00003 ok\r\n",
                "c00003",
                "INBOX"
            ),
            Ok((3, None))
        );
        assert!(
            parse_status_response(
                b"* STATUS \"Archive\" (MESSAGES 100)\r\nc00004 OK completed\r\n",
                "c00004",
                "INBOX"
            )
            .is_err()
        );
    }

    #[test]
    fn refused_or_malformed_status_replies_are_errors() {
        for (response, tag) in [
            (&b"c00001 NO [NONEXISTENT] no such folder\r\n"[..], "c00001"),
            (
                &b"* STATUS INBOX (UIDNEXT 4)\r\nc00001 OK\r\n"[..],
                "c00001",
            ),
            (
                &b"* STATUS INBOX (MESSAGES x)\r\nc00001 OK\r\n"[..],
                "c00001",
            ),
            (
                &b"* STATUS INBOX (MESSAGES 1)\r\n* STATUS Sent (MESSAGES 2)\r\nc00001 OK\r\n"[..],
                "c00001",
            ),
            (&b"c00001 OK nothing\r\n"[..], "c00001"),
        ] {
            assert!(
                parse_status_response(response, tag, "INBOX").is_err(),
                "{}",
                String::from_utf8_lossy(response)
            );
        }
    }

    /// Replies to each STATUS in turn and records what was sent.
    struct ScriptedServer {
        replies: Vec<Vec<u8>>,
        pending: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for ScriptedServer {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.pending.read(buffer)
        }
    }

    impl Write for ScriptedServer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.sent.extend_from_slice(data);
            if data.ends_with(b"\r\n") && !self.replies.is_empty() {
                self.pending = Cursor::new(self.replies.remove(0));
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn census(
        replies: Vec<&[u8]>,
        folders: &[&str],
        with_size: bool,
        deadline: Instant,
    ) -> (Result<crate::core::MessageCensus, String>, String) {
        census_with_bound(replies, folders, with_size, None, deadline)
    }

    fn census_with_bound(
        replies: Vec<&[u8]>,
        folders: &[&str],
        with_size: bool,
        oversized_bound: Option<u64>,
        deadline: Instant,
    ) -> (Result<crate::core::MessageCensus, String>, String) {
        let cancel = AtomicBool::new(false);
        let budget = super::super::MessageFetchBudget::for_probe(Duration::from_secs(30), &cancel);
        let mut server = ScriptedServer {
            replies: replies.into_iter().map(<[u8]>::to_vec).collect(),
            pending: Cursor::new(Vec::new()),
            sent: Vec::new(),
        };
        let result = count_account_messages(
            &mut server,
            "host",
            folders,
            with_size,
            oversized_bound,
            &budget,
            deadline,
        );
        (result, String::from_utf8(server.sent).unwrap())
    }

    #[test]
    fn census_sums_messages_and_sizes_across_folders() {
        let (result, sent) = census(
            vec![
                b"* STATUS INBOX (MESSAGES 10 SIZE 1000)\r\nc00001 OK\r\n",
                b"* STATUS \"Sent Items\" (MESSAGES 5 SIZE 500)\r\nc00002 OK\r\n",
            ],
            &["INBOX", "Sent Items"],
            true,
            Instant::now() + Duration::from_secs(30),
        );
        let census = result.unwrap();
        assert_eq!(census.messages, Some(15));
        assert_eq!(census.bytes, Some(1500));
        assert_eq!(census.folders_counted, 2);
        assert_eq!(census.incomplete_reason, None);
        assert_eq!(
            sent,
            "c00001 STATUS \"INBOX\" (MESSAGES SIZE UIDVALIDITY UIDNEXT)\r\nc00002 STATUS \"Sent Items\" (MESSAGES SIZE)\r\n"
        );
    }

    #[test]
    fn census_keeps_the_inbox_identity_for_same_mailbox_detection() {
        let (result, sent) = census(
            vec![
                b"* STATUS Archive (MESSAGES 3)\r\nc00001 OK\r\n",
                b"* STATUS INBOX (MESSAGES 10 UIDVALIDITY 77 UIDNEXT 11)\r\nc00002 OK\r\n",
            ],
            &["Archive", "inbox"],
            false,
            Instant::now() + Duration::from_secs(30),
        );
        let census = result.unwrap();
        assert_eq!(
            census.inbox_identity,
            Some(crate::core::InboxIdentity {
                uid_validity: 77,
                uid_next: 11,
                messages: 10,
            })
        );
        assert_eq!(census.messages, Some(13));
        assert!(
            sent.ends_with("STATUS \"inbox\" (MESSAGES UIDVALIDITY UIDNEXT)\r\n"),
            "{sent}"
        );
    }

    #[test]
    fn body_verification_counts_messages_above_its_bound_before_the_transfer() {
        use crate::core::OversizedCount;
        let (result, sent) = census_with_bound(
            vec![
                b"* STATUS INBOX (MESSAGES 10 UIDVALIDITY 44 UIDNEXT 55)\r\nc00001 OK\r\n",
                b"* STATUS Empty (MESSAGES 0)\r\nc00002 OK\r\n",
                b"* STATUS Archive (MESSAGES 4)\r\nc00003 OK\r\n",
                b"* 10 EXISTS\r\n* OK [UIDVALIDITY 7] ok\r\no00001 OK [READ-ONLY] done\r\n",
                b"* SEARCH 3 9\r\no00002 OK SEARCH done\r\n",
                b"* 4 EXISTS\r\no00003 OK [READ-ONLY] done\r\n",
                b"* SEARCH\r\no00004 OK SEARCH done\r\n",
            ],
            &["INBOX", "Empty", "Archive"],
            false,
            Some(1_048_576),
            Instant::now() + Duration::from_secs(30),
        );
        let census = result.unwrap();
        assert_eq!(census.messages, Some(14));
        assert_eq!(census.oversized, OversizedCount::Counted(2));
        assert!(
            sent.ends_with(
                "o00001 EXAMINE \"INBOX\"\r\no00002 UID SEARCH LARGER 1048576\r\no00003 EXAMINE \"Archive\"\r\no00004 UID SEARCH LARGER 1048576\r\n"
            ),
            "empty folders are not searched, and nothing is selected for writing: {sent}"
        );

        // A refused search leaves the count unknown, never zero.
        let (result, _) = census_with_bound(
            vec![
                b"* STATUS INBOX (MESSAGES 1)\r\nc00001 OK\r\n",
                b"o00001 OK [READ-ONLY] done\r\n",
                b"o00002 BAD unsupported\r\n",
            ],
            &["INBOX"],
            false,
            Some(10),
            Instant::now() + Duration::from_secs(30),
        );
        assert!(matches!(
            result.unwrap().oversized,
            OversizedCount::Unknown(_)
        ));
    }

    #[test]
    fn search_counts_come_from_untagged_search_lines() {
        assert_eq!(
            super::parse_search_count(b"* SEARCH 1 2 3\r\n* SEARCH 9\r\nt1 OK\r\n", "t1"),
            Ok(4)
        );
        assert_eq!(
            super::parse_search_count(b"* SEARCH\r\nt1 OK\r\n", "t1"),
            Ok(0)
        );
        assert!(super::parse_search_count(b"t1 OK\r\n", "t1").is_err());
        assert!(super::parse_search_count(b"* SEARCH x\r\nt1 OK\r\n", "t1").is_err());
        assert!(super::parse_search_count(b"t1 NO nope\r\n", "t1").is_err());
    }

    #[test]
    fn a_refused_folder_leaves_the_census_incomplete_not_undercounted() {
        let (result, _) = census(
            vec![
                b"* STATUS INBOX (MESSAGES 10 UIDVALIDITY 44 UIDNEXT 55)\r\nc00001 OK\r\n",
                b"c00002 NO [NONEXISTENT] gone\r\n",
            ],
            &["INBOX", "Gone"],
            false,
            Instant::now() + Duration::from_secs(30),
        );
        let census = result.unwrap();
        assert_eq!(census.messages, None);
        assert_eq!(census.folders_counted, 1);
        assert_eq!(
            census.inbox_identity,
            Some(crate::core::InboxIdentity {
                uid_validity: 44,
                uid_next: 55,
                messages: 10,
            })
        );
        assert!(census.incomplete_reason.unwrap().contains("refused STATUS"));
    }

    #[test]
    fn missing_sizes_or_an_expired_time_budget_are_reported() {
        let (result, _) = census(
            vec![
                b"* STATUS INBOX (MESSAGES 1 SIZE 10)\r\nc00001 OK\r\n",
                b"* STATUS Sent (MESSAGES 2)\r\nc00002 OK\r\n",
            ],
            &["INBOX", "Sent"],
            true,
            Instant::now() + Duration::from_secs(30),
        );
        let census = result.unwrap();
        assert_eq!((census.messages, census.bytes), (Some(3), None));

        let (result, sent) = census_expired();
        let census = result.unwrap();
        assert_eq!(census.messages, None);
        assert!(census.incomplete_reason.unwrap().contains("time limit"));
        assert!(sent.is_empty());
    }

    fn census_expired() -> (Result<crate::core::MessageCensus, String>, String) {
        census(Vec::new(), &["INBOX"], false, Instant::now())
    }

    #[test]
    fn too_many_folders_are_not_counted() {
        let folders = vec!["F"; super::MAX_CENSUS_FOLDERS + 1];
        let (result, sent) = census(
            Vec::new(),
            &folders,
            false,
            Instant::now() + Duration::from_secs(30),
        );
        assert!(
            result
                .unwrap()
                .incomplete_reason
                .unwrap()
                .contains("census limit")
        );
        assert!(sent.is_empty());
    }
}
