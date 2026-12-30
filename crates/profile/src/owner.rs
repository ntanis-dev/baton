//! Whose a conversation is, by Claude Code's own record of it.
//!
//! Claude Code (2.1.339 and later) writes into a conversation's transcript the account it was started
//! on: a `session-owner` row, `{ "type": "session-owner", "accountUuid", "organizationUuid", ... }`,
//! as its first line and again as the file grows. The row keeps naming that account however often the
//! conversation moves. Before the conversation goes on under another sign-in, Claude Code asks whether
//! it may ("This session belongs to another account": exit, change the login, or go on in a copy), and
//! that question would stop every move Baton makes.
//!
//! `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1` is Claude Code's own switch for the question. Baton sets it on
//! a launch that resumes a conversation one of its accounts started ([`started_on_ours`]), and on no
//! other: a conversation started on an account Baton does not have is still asked about.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use baton_core::config::Config;
use baton_core::json::Get;
use baton_core::paths::{Paths, global_config_file, is_id, profile_dir};
use serde_json::Value;

use crate::claude_json::load;

/// Claude Code's switch for the question: set to `1`, a conversation goes on under the sign-in it is
/// opened with, without asking whose it is.
pub const ACCOUNT_DIALOG_OFF: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";

/// How much of a transcript's start is read for the row: its first line, as a rule.
const HEAD: u64 = 64 * 1024;

/// How much of its end: where the row is written again, within a few dozen KB of the end on record.
const TAIL: u64 = 1024 * 1024;

/// An account as a transcript records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    /// Its `accountUuid`.
    pub account: String,
    /// Its `organizationUuid`, when the row has one.
    pub organization: Option<String>,
}

/// The transcript Claude Code opens for a conversation under an account's profile:
/// `<profile>/projects/<folder>/<id>.jsonl`, in whichever folder holds it. None when none does.
pub fn transcript_of(paths: &Paths, account: &str, session: &str) -> Option<PathBuf> {
    if !is_id(session) {
        return None;
    }
    let name = format!("{session}.jsonl");
    fs::read_dir(profile_dir(paths, account).join("projects"))
        .ok()?
        .flatten()
        .map(|folder| folder.path().join(&name))
        .find(|file| file.is_file())
}

/// The account a transcript says its conversation belongs to: the last `session-owner` row in its
/// first [`HEAD`] bytes or its last [`TAIL`] bytes, the end first. None when neither has one.
pub fn recorded_owner(file: &Path) -> Option<Owner> {
    let mut file = File::open(file).ok()?;
    let size = file.metadata().ok()?.len();
    if size <= HEAD + TAIL {
        return last_owner(&read_from(&mut file, 0, size)?, false);
    }
    last_owner(&read_from(&mut file, size - TAIL, TAIL)?, true)
        .or_else(|| last_owner(&read_from(&mut file, 0, HEAD)?, false))
}

/// `length` bytes of the file from `start`.
fn read_from(file: &mut File, start: u64, length: u64) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// The last owner row among these lines. `cut` says the bytes start inside a line, which is passed
/// over; a line cut at the end does not read as JSON and is passed over too.
fn last_owner(bytes: &[u8], cut: bool) -> Option<Owner> {
    bytes
        .split(|byte| *byte == b'\n')
        .skip(usize::from(cut))
        .filter(|line| line.windows(15).any(|word| word == b"\"session-owner\""))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|row| row.text("type") == Some("session-owner"))
        .filter_map(|row| {
            Some(Owner {
                account: row.word("accountUuid")?.to_owned(),
                organization: row.word("organizationUuid").map(str::to_owned),
            })
        })
        .last()
}

/// The account of Baton's that is this owner: the first whose profile is signed in to that account
/// (and to that organization, when the row names one).
pub fn ours(paths: &Paths, config: &Config, owner: &Owner) -> Option<String> {
    config
        .accounts
        .iter()
        .find(|account| {
            let Some(own) = load(&global_config_file(paths, &account.id)).json() else {
                return false;
            };
            let signed = own.at("oauthAccount");
            signed.text("accountUuid") == Some(owner.account.as_str())
                && owner
                    .organization
                    .as_deref()
                    .is_none_or(|organization| signed.text("organizationUuid") == Some(organization))
        })
        .map(|account| account.id.clone())
}

/// The account of Baton's that started a conversation, as the transcript Claude Code opens for it under
/// `account`'s profile records it. None when the transcript is not there, records no owner, or its
/// owner is none of Baton's accounts: Claude Code then decides for itself whether to ask.
pub fn started_on_ours(paths: &Paths, config: &Config, account: &str, session: &str) -> Option<String> {
    let owner = recorded_owner(&transcript_of(paths, account, session)?)?;
    ours(paths, config, &owner)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails loudly on purpose")]

    use super::*;
    use baton_core::config::normalize_config;
    use serde_json::json;

    const SID: &str = "6f0b2d4e-1c3a-4b5d-8e9f-0a1b2c3d4e5f";

    fn owner_row(account: &str, organization: &str) -> String {
        json!({
            "type": "session-owner",
            "accountUuid": account,
            "organizationUuid": organization,
            "sessionId": SID,
        })
        .to_string()
    }

    fn filler(bytes: usize) -> String {
        let text = "x".repeat(bytes);
        json!({ "type": "user", "message": text }).to_string()
    }

    fn write_lines(file: &Path, lines: &[String]) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, lines.join("\n") + "\n").unwrap();
    }

    fn owner(account: &str, organization: &str) -> Option<Owner> {
        Some(Owner {
            account: account.to_owned(),
            organization: Some(organization.to_owned()),
        })
    }

    #[test]
    fn the_owner_is_read_from_the_first_line_or_from_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.jsonl");
        write_lines(&file, &[owner_row("a", "o"), filler(10)]);
        assert_eq!(recorded_owner(&file), owner("a", "o"));
        // Past the head, and written again near the end: the end's last row counts.
        let big = (HEAD + TAIL) as usize;
        write_lines(
            &file,
            &[
                filler(10),
                filler(big),
                owner_row("a", "o"),
                owner_row("b", "p"),
                filler(10),
            ],
        );
        assert_eq!(recorded_owner(&file), owner("b", "p"));
        // Only in the head of a long file.
        write_lines(&file, &[owner_row("a", "o"), filler(big)]);
        assert_eq!(recorded_owner(&file), owner("a", "o"));
        // In neither: nothing is said.
        write_lines(&file, &[filler(10), filler(big)]);
        assert_eq!(recorded_owner(&file), None);
        write_lines(&file, &[filler(10)]);
        assert_eq!(recorded_owner(&file), None);
        assert_eq!(recorded_owner(&dir.path().join("missing.jsonl")), None);
    }

    #[test]
    fn a_row_that_only_mentions_an_owner_is_not_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.jsonl");
        let mention = json!({ "type": "user", "message": "\"session-owner\"" }).to_string();
        let half = owner_row("a", "o")[..40].to_owned();
        write_lines(&file, &[mention, half]);
        assert_eq!(recorded_owner(&file), None);
    }

    /// A home with these accounts, each signed in as `<id>-uuid` in `<id>-org`.
    fn home(ids: &[&str]) -> (tempfile::TempDir, Paths, Config) {
        let dir = tempfile::tempdir().unwrap();
        let paths = baton_core::paths::baton_paths(dir.path());
        let accounts: Vec<Value> = ids
            .iter()
            .map(|id| json!({ "id": id, "name": id, "mark": "normal" }))
            .collect();
        let config = normalize_config(&json!({ "version": 1, "accounts": accounts }));
        for id in ids {
            let signed = json!({ "oauthAccount": {
                "accountUuid": format!("{id}-uuid"),
                "organizationUuid": format!("{id}-org"),
            } });
            let file = global_config_file(&paths, id);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, signed.to_string()).unwrap();
        }
        (dir, paths, config)
    }

    #[test]
    fn an_owner_is_ours_when_an_account_is_signed_in_as_it() {
        let (_dir, paths, config) = home(&["one", "two"]);
        let is = |account: &str, organization: Option<&str>| {
            let owner = Owner {
                account: account.to_owned(),
                organization: organization.map(str::to_owned),
            };
            ours(&paths, &config, &owner)
        };
        assert_eq!(is("two-uuid", Some("two-org")), Some("two".to_owned()));
        assert_eq!(is("two-uuid", None), Some("two".to_owned()));
        assert_eq!(is("two-uuid", Some("one-org")), None, "another organization");
        assert_eq!(is("someone-else", Some("two-org")), None);
    }

    #[test]
    fn a_conversation_is_found_in_any_folder_of_the_profile() {
        let (_dir, paths, config) = home(&["one", "two"]);
        let projects = profile_dir(&paths, "two").join("projects");
        fs::create_dir_all(projects.join("E--elsewhere")).unwrap();
        let file = projects.join("E--work").join(format!("{SID}.jsonl"));
        write_lines(&file, &[owner_row("one-uuid", "one-org"), filler(10)]);
        assert_eq!(transcript_of(&paths, "two", SID), Some(file.clone()));
        assert_eq!(
            started_on_ours(&paths, &config, "two", SID),
            Some("one".to_owned())
        );
        assert_eq!(transcript_of(&paths, "two", "../x"), None);
        assert_eq!(transcript_of(&paths, "one", SID), None);
        assert_eq!(started_on_ours(&paths, &config, "one", SID), None);
        write_lines(&file, &[owner_row("stranger", "one-org")]);
        assert_eq!(started_on_ours(&paths, &config, "two", SID), None);
    }
}
