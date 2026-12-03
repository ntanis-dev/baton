//! Orchestrators: conversations that move only when they say so.
//!
//! An orchestrator is a conversation that runs work of its own (subagents, workflows) and must not be
//! moved in the middle of it. It is started as one (`baton --orchestrator`) or says it is one (`baton
//! orchestrate join`); a mark in its session's folder says so, and stays with the conversation from
//! account to account.
//!
//! When the wrapper of an orchestrator decides at a turn end that its account should be left (over a
//! threshold, short for the work ahead, a rebalance after a compaction), it does not move it. It opens
//! a send-off for the account instead: every orchestrator on that account is told to prepare (by
//! Baton's hooks, the next time Claude Code runs one there), and each says when it is ready (`baton
//! orchestrate go`). Once every orchestrator on the account has said so, they are all asked to move,
//! to the same account, and each moves at its turn's end. A limit Claude Code hits first moves a
//! conversation at once, as it always does: it is then on another account and no longer waited for.
//!
//! What it holds: `sessions/<id>/orchestrator.json` (the mark), and `orchestration/<account>.json`
//! (the send-off of an account: since when, why, who said go, who was told), changed under one lock.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::clock::{Ms, iso};
use crate::config::By;
use crate::env::Env;
use crate::fsutil::{read_json, read_json_as, remove_file, write_json_atomic};
use crate::hop::{HopRequest, hop};
use crate::json::Get;
use crate::oslock::OsLock;
use crate::paths::Paths;
use crate::sessions::{list_wrappers, lock_holder, read_session_file, session_dir, valid_id, wrapper_file};

/// How long a change waits for another baton changing the send-offs.
const LOCK_WAIT: Duration = Duration::from_secs(3);

/// The reasons to move that wait for the orchestrators: Baton's own choices. A limit Claude Code
/// hit, a move somebody asked for and a wait for an account do not.
pub const WAITED_FOR: [&str; 3] = ["threshold", "planned", "compaction"];

/// The mark of an orchestrator, in its session's folder.
const MARK: &str = "orchestrator.json";

/// Whether a conversation is an orchestrator.
pub fn is_orchestrator(paths: &Paths, session: &str) -> bool {
    session_dir(paths, session).is_some_and(|dir| dir.join(MARK).exists())
}

/// Marks a conversation as an orchestrator (`by`: `start`, `join`), or takes the mark away.
pub fn mark(paths: &Paths, session: &str, on: bool, by: &str, now: Ms) -> io::Result<()> {
    let Some(dir) = session_dir(paths, session) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Not a session id: {session}"),
        ));
    };
    if on {
        if dir.join(MARK).exists() {
            return Ok(());
        }
        write_json_atomic(&dir.join(MARK), &json!({ "at": iso(now), "by": by }))
    } else {
        remove_file(&dir.join(MARK))
    }
}

/// The send-off of one account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOff {
    /// The account to be left.
    pub account: String,
    /// When it was asked for.
    pub since: String,
    /// Why: `threshold`, `planned`, `compaction`.
    pub reason: String,
    /// The windows that are short or over, when the reason has them.
    #[serde(default)]
    pub windows: Vec<String>,
    /// The conversations that said go, and when.
    #[serde(default)]
    pub gos: BTreeMap<String, String>,
    /// The conversations that were told, and when.
    #[serde(default)]
    pub told: BTreeMap<String, String>,
}

/// An orchestrator a send-off waits for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Member {
    /// Its conversation.
    pub session: String,
    /// The wrapper running it.
    pub wrapper: String,
    /// When it said go.
    pub go: Option<String>,
    /// When it was told.
    pub told: Option<String>,
}

/// A send-off and the orchestrators on its account now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Pending {
    /// The send-off.
    #[serde(flatten)]
    pub send_off: SendOff,
    /// The orchestrators on the account, running now.
    pub members: Vec<Member>,
}

impl Pending {
    /// How many said go.
    pub fn ready(&self) -> usize {
        self.members.iter().filter(|member| member.go.is_some()).count()
    }
}

/// The folder of the send-offs.
fn dir(paths: &Paths) -> PathBuf {
    paths.root.join("orchestration")
}

/// The send-off file of an account.
fn file(paths: &Paths, account: &str) -> Option<PathBuf> {
    valid_id(account).then(|| dir(paths).join(format!("{account}.json")))
}

/// The lock every change of the send-offs is made under.
fn lock(paths: &Paths) -> io::Result<OsLock> {
    OsLock::take(&paths.run.join("orchestration.lock"), LOCK_WAIT)?
        .ok_or_else(|| io::Error::other("another baton is changing the send-offs; try again"))
}

/// The send-off of an account, when there is one.
pub fn read(paths: &Paths, account: &str) -> Option<SendOff> {
    read_json_as(&file(paths, account)?)
}

/// Saves a send-off.
fn save(paths: &Paths, send_off: &SendOff) -> io::Result<()> {
    let Some(file) = file(paths, &send_off.account) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an account id"));
    };
    write_json_atomic(&file, send_off)
}

/// The orchestrators running on an account now: the conversations of its wrappers that carry the mark.
pub fn members(paths: &Paths, account: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for record in list_wrappers(paths) {
        if record.text("account") != Some(account) {
            continue;
        }
        let (Some(session), Some(wrapper)) = (record.word("session"), record.word("wrapper")) else {
            continue;
        };
        if is_orchestrator(paths, session) && !out.iter().any(|(own, _)| own == session) {
            out.push((session.to_owned(), wrapper.to_owned()));
        }
    }
    out
}

/// A send-off with its orchestrators now.
fn with_members(paths: &Paths, send_off: SendOff) -> Pending {
    let members = members(paths, &send_off.account)
        .into_iter()
        .map(|(session, wrapper)| Member {
            go: send_off.gos.get(&session).cloned(),
            told: send_off.told.get(&session).cloned(),
            session,
            wrapper,
        })
        .collect();
    Pending { send_off, members }
}

/// The send-off of an account with its orchestrators, when there is one.
pub fn pending(paths: &Paths, account: &str) -> Option<Pending> {
    read(paths, account).map(|send_off| with_members(paths, send_off))
}

/// Every send-off there is, with its orchestrators.
pub fn every(paths: &Paths) -> Vec<Pending> {
    let Ok(entries) = fs::read_dir(dir(paths)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
        .iter()
        .filter_map(|name| name.strip_suffix(".json"))
        .filter_map(|account| pending(paths, account))
        .collect()
}

/// Opens the send-off of an account, unless one is open. Returns whether it was opened now.
pub fn open(paths: &Paths, account: &str, reason: &str, windows: &[String], now: Ms) -> io::Result<bool> {
    let _lock = lock(paths)?;
    if read(paths, account).is_some() {
        return Ok(false);
    }
    save(
        paths,
        &SendOff {
            account: account.to_owned(),
            since: iso(now),
            reason: reason.to_owned(),
            windows: windows.to_vec(),
            ..SendOff::default()
        },
    )?;
    Ok(true)
}

/// What came of a send-off once its orchestrators were looked at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Settled {
    /// Every orchestrator said go: each was asked to move, all to the same account.
    Released {
        /// The account they move to.
        to: String,
        /// The conversations.
        sessions: Vec<String>,
    },
    /// No orchestrator is on the account any more: nothing to wait for.
    Dropped,
}

/// Looks at the send-off of an account: when every orchestrator on it said go, asks each to move,
/// all to the account Baton picks for the first; when none is left there, lets it go. None while it
/// waits, and when no account is open to move to (it then waits on).
pub fn settle(paths: &Paths, account: &str, now: Ms) -> io::Result<Option<Settled>> {
    let _lock = lock(paths)?;
    let Some(pending) = pending(paths, account) else {
        return Ok(None);
    };
    if pending.members.is_empty() {
        remove_file(&file(paths, account).unwrap_or_default())?;
        return Ok(Some(Settled::Dropped));
    }
    if pending.members.iter().any(|member| member.go.is_none()) {
        return Ok(None);
    }
    let env = Env::new();
    let ask = |session: &str, to: Option<&str>| {
        hop(
            paths,
            &HopRequest {
                session: Some(session),
                to,
                to_by: By::Id,
                env: &env,
                by: "orchestrator",
                now,
            },
        )
    };
    // Where Baton would move the first is where they all go. With no account to go to, they all wait
    // on, their gos kept.
    let Ok(first) = ask(&pending.members[0].session, None) else {
        return Ok(None);
    };
    let to = first.to_id;
    let sessions: Vec<String> = pending
        .members
        .iter()
        .filter(|member| ask(&member.session, Some(&to)).is_ok())
        .map(|member| member.session.clone())
        .collect();
    remove_file(&file(paths, account).unwrap_or_default())?;
    Ok(Some(Settled::Released { to, sessions }))
}

/// The account a conversation runs on now, from its wrapper.
pub fn account_of(paths: &Paths, session: &str) -> Option<String> {
    let holder = lock_holder(paths, session)?;
    let wrapper = holder
        .text("wrapper")
        .and_then(|w| read_json(&wrapper_file(paths, w)));
    wrapper
        .as_ref()
        .and_then(|w| w.word("account"))
        .or_else(|| holder.word("account"))
        .map(str::to_owned)
}

/// What a go did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Go {
    /// How many orchestrators on the account said go, this one included.
    pub ready: usize,
    /// How many there are.
    pub of: usize,
    /// What came of it: the move, once every one said go.
    pub settled: Option<Settled>,
}

/// A conversation says it is ready to be moved. The error says why it cannot: it is no orchestrator,
/// runs under no baton, or no send-off waits for it.
pub fn go(paths: &Paths, session: &str, now: Ms) -> Result<Go, String> {
    if !is_orchestrator(paths, session) {
        return Err(
            "This conversation is not an orchestrator (baton orchestrate join makes it one).".to_owned(),
        );
    }
    let Some(account) = account_of(paths, session) else {
        return Err("This conversation does not run under baton.".to_owned());
    };
    {
        let _lock = lock(paths).map_err(|error| error.to_string())?;
        let Some(mut send_off) = read(paths, &account) else {
            return Err("No send-off waits for this conversation.".to_owned());
        };
        send_off.gos.entry(session.to_owned()).or_insert_with(|| iso(now));
        save(paths, &send_off).map_err(|error| error.to_string())?;
    }
    let settled = settle(paths, &account, now).map_err(|error| error.to_string())?;
    let (ready, of) = match pending(paths, &account) {
        Some(pending) => (pending.ready(), pending.members.len()),
        None => {
            let count = match &settled {
                Some(Settled::Released { sessions, .. }) => sessions.len(),
                _ => 1,
            };
            (count, count)
        }
    };
    Ok(Go { ready, of, settled })
}

/// What to tell an orchestrator about the send-off it is part of, once: None when there is none, it
/// is no orchestrator on that account, or it was told already. Names no account.
pub fn tell(paths: &Paths, account: &str, session: &str, now: Ms) -> Option<String> {
    if !is_orchestrator(paths, session) {
        return None;
    }
    let _lock = lock(paths).ok()?;
    let mut send_off = read(paths, account)?;
    if send_off.told.contains_key(session) || send_off.gos.contains_key(session) {
        return None;
    }
    let pending = with_members(paths, send_off.clone());
    if !pending.members.iter().any(|member| member.session == session) {
        return None;
    }
    send_off.told.insert(session.to_owned(), iso(now));
    save(paths, &send_off).ok()?;
    Some(message(&send_off.reason, pending.members.len()))
}

/// The words an orchestrator is told: why its account is to be left, with how many others, and what
/// to do. No account is named.
pub fn message(reason: &str, members: usize) -> String {
    let why = match reason {
        "threshold" => "is over its usage threshold",
        "planned" => "is running short for the work ahead",
        _ => "has less room left than another one",
    };
    let together = match members {
        0 | 1 => "This conversation is the only orchestrator on it.".to_owned(),
        n => format!("{n} orchestrator conversations run on it, this one included, and they move together."),
    };
    format!(
        "Baton: the account this conversation runs on {why}, so it is to move to another account. \
         {together} Prepare for the send-off: let your subagents finish, or stop them at a point you \
         can pick up from, and note anything you will need after. The conversation goes on with all of \
         its context on the next account. When this conversation is ready, run `baton orchestrate go`. \
         The move happens once every orchestrator on the account has said go; should the account's \
         limit be reached first, a conversation moves at once."
    )
}

/// What the wrapper of an orchestrator decided at a turn end, for the Stop hook that waits for it.
pub fn write_decision(paths: &Paths, session: &str, turn_at: Ms, send_off: bool) -> io::Result<()> {
    crate::sessions::write_session_file(
        paths,
        session,
        "decision.json",
        &json!({ "turnAt": iso(turn_at), "sendOff": send_off }),
    )
}

/// When the last decision of a conversation's wrapper was about: the turn end it answered.
pub fn decided_turn(paths: &Paths, session: &str) -> Option<Ms> {
    read_session_file(paths, session, "decision.json")
        .and_then(|decision| crate::clock::ms_of(decision.at("turnAt")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::baton_paths;
    use crate::sessions::{SessionLock, acquire_lock, hold_wrapper, write_session_file};

    const NOW: Ms = 1_780_000_000_000;

    /// A home with two accounts and a usage reading for each that leaves room.
    fn home() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = baton_paths(dir.path());
        write_json_atomic(
            &paths.config,
            &json!({ "accounts": [{ "id": "work", "name": "Work" }, { "id": "spare", "name": "Spare" }] }),
        )
        .unwrap();
        (dir, paths)
    }

    /// A conversation running under a wrapper of this process, on an account.
    struct Running {
        _session: SessionLock,
        _wrapper: OsLock,
    }

    fn run(paths: &Paths, session: &str, wrapper: &str, account: &str) -> Running {
        let held = acquire_lock(
            paths,
            session,
            &json!({ "pid": std::process::id(), "wrapper": wrapper, "account": account }),
        )
        .taken()
        .unwrap();
        let running = hold_wrapper(paths, wrapper).unwrap();
        write_json_atomic(
            &wrapper_file(paths, wrapper),
            &json!({ "pid": std::process::id(), "wrapper": wrapper, "account": account, "session": session }),
        )
        .unwrap();
        write_session_file(paths, session, "turn.json", &json!({ "state": "running" })).unwrap();
        Running {
            _session: held,
            _wrapper: running,
        }
    }

    const A: &str = "0a1b2c3d-0000-4000-8000-00000000000a";
    const B: &str = "0a1b2c3d-0000-4000-8000-00000000000b";
    const C: &str = "0a1b2c3d-0000-4000-8000-00000000000c";

    #[test]
    fn every_orchestrator_on_the_account_is_told_once_and_they_move_together_when_all_said_go() {
        let (_dir, paths) = home();
        let _a = run(&paths, A, "w-a", "work");
        let _b = run(&paths, B, "w-b", "work");
        // A conversation that is no orchestrator is not waited for.
        let _c = run(&paths, C, "w-c", "work");
        mark(&paths, A, true, "start", NOW).unwrap();
        mark(&paths, B, true, "join", NOW).unwrap();
        assert!(is_orchestrator(&paths, A) && !is_orchestrator(&paths, C));
        assert!(open(&paths, "work", "threshold", &["five_hour".into()], NOW).unwrap());
        assert!(
            !open(&paths, "work", "planned", &[], NOW).unwrap(),
            "one at a time"
        );
        let pending = pending(&paths, "work").unwrap();
        assert_eq!(
            pending
                .members
                .iter()
                .map(|m| m.session.as_str())
                .collect::<Vec<_>>(),
            [A, B]
        );
        // Told once each, with no account's name.
        let told = tell(&paths, "work", A, NOW).unwrap();
        assert!(told.contains("over its usage threshold") && told.contains("2 orchestrator"));
        assert!(!told.contains("Work") && !told.contains("work"));
        assert_eq!(tell(&paths, "work", A, NOW), None);
        assert_eq!(tell(&paths, "work", C, NOW), None);
        assert_eq!(tell(&paths, "spare", B, NOW), None);
        // One go of two: nothing moves.
        let first = go(&paths, A, NOW + 1).unwrap();
        assert_eq!((first.ready, first.of, first.settled.clone()), (1, 2, None));
        assert!(read_session_file(&paths, A, "hop.json").is_none());
        // A go said before being told counts, and stops the telling.
        assert_eq!(
            go(&paths, A, NOW + 2).unwrap().ready,
            1,
            "a second go changes nothing"
        );
        // The last go: both are asked to move, to the same account, and the send-off is over.
        let last = go(&paths, B, NOW + 3).unwrap();
        assert_eq!(
            last.settled,
            Some(Settled::Released {
                to: "spare".into(),
                sessions: vec![A.into(), B.into()]
            })
        );
        for session in [A, B] {
            let asked = read_session_file(&paths, session, "hop.json").unwrap();
            assert_eq!(
                (asked["to"].as_str(), asked["by"].as_str()),
                (Some("spare"), Some("orchestrator"))
            );
        }
        assert!(read_session_file(&paths, C, "hop.json").is_none());
        assert_eq!(read(&paths, "work"), None);
        assert_eq!(
            go(&paths, A, NOW + 4).unwrap_err(),
            "No send-off waits for this conversation."
        );
    }

    #[test]
    fn a_send_off_waits_only_for_orchestrators_still_on_the_account() {
        let (_dir, paths) = home();
        let a = run(&paths, A, "w-a", "work");
        let _b = run(&paths, B, "w-b", "work");
        mark(&paths, A, true, "start", NOW).unwrap();
        mark(&paths, B, true, "start", NOW).unwrap();
        open(&paths, "work", "planned", &[], NOW).unwrap();
        assert_eq!(go(&paths, B, NOW).unwrap().of, 2);
        // A ends (or moved at its limit): B's go is all there is to wait for.
        drop(a);
        remove_file(&wrapper_file(&paths, "w-a")).unwrap();
        assert_eq!(
            settle(&paths, "work", NOW + 1).unwrap(),
            Some(Settled::Released {
                to: "spare".into(),
                sessions: vec![B.into()]
            })
        );
        // None left at all: the send-off goes.
        open(&paths, "spare", "threshold", &[], NOW).unwrap();
        assert_eq!(settle(&paths, "spare", NOW).unwrap(), Some(Settled::Dropped));
        assert!(every(&paths).is_empty());
    }

    #[test]
    fn who_cannot_say_go() {
        let (_dir, paths) = home();
        let _a = run(&paths, A, "w-a", "work");
        assert!(go(&paths, A, NOW).unwrap_err().contains("not an orchestrator"));
        mark(&paths, A, true, "join", NOW).unwrap();
        assert_eq!(
            go(&paths, A, NOW).unwrap_err(),
            "No send-off waits for this conversation."
        );
        mark(&paths, B, true, "join", NOW).unwrap();
        assert_eq!(
            go(&paths, B, NOW).unwrap_err(),
            "This conversation does not run under baton."
        );
        mark(&paths, A, false, "leave", NOW).unwrap();
        assert!(!is_orchestrator(&paths, A));
        assert!(mark(&paths, "../x", true, "join", NOW).is_err());
    }
}
