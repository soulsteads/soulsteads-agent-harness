//! NH3-B07a: bounded, identified operator follow-ups through a durable session
//! inbox (`<session>.inbox/`, beside the journal and lock).
//!
//! * [`enqueue`] runs WITHOUT the session lock and never touches the journal:
//!   it validates, writes one private file (temp then no-replace rename) and
//!   returns `queued`. Single execution writer is preserved because only the
//!   lock holder ever appends `Record::FollowUp`.
//! * [`drain`] runs in the lock-holding run at the top-of-loop checkpoint: FIFO,
//!   capped per checkpoint, journal `injected` durably BEFORE the model request.
//! * [`settle`] runs on run finish and on resume: files already journaled
//!   `injected` (crash between append and unlink) are only deleted; the rest
//!   end `rejected(owner_run_ended)`. Nothing is replayed or lost silently.
//!
//! Consumed-but-not-injected files are renamed to `<name>.rejected` (a sibling,
//! because private state is only renamed within one directory) and are never
//! read again. Follow-up ids are single use per session.
use crate::error::HarnessError;
use crate::instructions::sha256_hex;
use crate::journal::{Journal, Record, SessionStore};
use crate::provider::Message;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::time::{Duration, SystemTime};

pub const MAX_FOLLOWUP_BYTES: usize = 8 * 1024;
pub const MAX_QUEUE_DEPTH: usize = 8;
pub const DRAIN_CAP: usize = 4;
/// Prefix of every injected follow-up; forged copies in a body are neutralized.
pub const PREFIX: &str = "[Operator follow-up";
/// Orphaned `.tmp-*` claims older than this are pruned.
pub const TMP_MAX_AGE: Duration = Duration::from_secs(600);
const SEQ_ATTEMPTS: usize = 32;
const ADMISSION_LOCK: &str = ".admission.lock";
const ADMISSION_OPEN: &str = ".admission-open";
const ADMISSION_CLOSED: &str = ".admission-closed";
const MARKERS: [&str; 3] = [PREFIX, "[HARNESS NOTIFICATION", "<<<JOB_OUTPUT_TAIL"];
/// Largest acceptable file: a body of MAX bytes may escape to 6x in JSON.
const MAX_FILE_BYTES: usize = MAX_FOLLOWUP_BYTES * 6 + 1024;

#[derive(Debug, Serialize, Deserialize)]
struct Item {
    followup_id: String,
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    body: String,
    created_at: u64,
}

/// Acknowledgement of an accepted follow-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub followup_id: String,
    pub seq: u64,
    pub state: &'static str,
}

fn refuse(why: impl std::fmt::Display) -> HarnessError {
    HarnessError::SessionInvalid(format!("follow-up rejected: {why}"))
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// All entry names of the inbox (empty when it does not exist yet).
fn all_names(store: &SessionStore, dir: &std::path::Path) -> Result<Vec<String>, HarnessError> {
    match crate::private::list_names(store.home(), dir) {
        Ok(n) => Ok(n),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

/// Live queued names (`<20-digit seq>-<id>.json`), FIFO strictly by sequence
/// (zero padded, so lexical order is numeric order).
fn live(names: &[String]) -> Vec<String> {
    let mut v: Vec<String> = names
        .iter()
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .cloned()
        .collect();
    v.sort();
    v
}

fn pending(store: &SessionStore, dir: &std::path::Path) -> Result<Vec<String>, HarnessError> {
    Ok(live(&all_names(store, dir)?))
}

/// Serialize every acknowledgement with the terminal close/settle path. This
/// lock is deliberately distinct from the session writer lock: the engine takes
/// writer then admission; steer takes admission only and never writes a journal.
fn admission_lock(store: &SessionStore, dir: &std::path::Path) -> Result<File, HarnessError> {
    lock_admission(store, dir, true)
}

fn lock_admission(
    store: &SessionStore,
    dir: &std::path::Path,
    wait: bool,
) -> Result<File, HarnessError> {
    crate::private::ensure_dirs(store.home(), dir)?;
    let f = crate::private::open_lock(store.home(), &dir.join(ADMISSION_LOCK))?;
    if wait {
        f.lock()?;
    } else {
        match f.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(refuse("inbox admission is busy"))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    Ok(f)
}

/// Serialize owned-child admission with recorded cancellation by its parent.
/// When both inbox locks are needed, take the parent's first.
pub(crate) fn parent_admission(
    store: &SessionStore,
    session_id: &str,
) -> Result<File, HarnessError> {
    admission_lock(store, &store.inbox_dir(session_id)?)
}

fn marker(store: &SessionStore, dir: &std::path::Path, name: &str) -> Result<(), HarnessError> {
    match crate::private::create_new(store.home(), &dir.join(name), false) {
        Ok(f) => {
            f.sync_all()?;
            crate::private::sync_dir(store.home(), dir)?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Reopen admission only after crash-left follow-ups have been settled. The
/// caller holds the session writer lock before taking this admission lock.
pub fn activate(store: &SessionStore, session_id: &str) -> Result<(), HarnessError> {
    let dir = store.inbox_dir(session_id)?;
    let _admission = admission_lock(store, &dir)?;
    crate::private::remove_quiet(store.home(), &dir.join(ADMISSION_CLOSED));
    if crate::private::is_file(store.home(), &dir.join(ADMISSION_CLOSED)) {
        return Err(refuse("could not reopen follow-up admission"));
    }
    marker(store, &dir, ADMISSION_OPEN)?;
    crate::private::remove_quiet(store.home(), &dir.join(ADMISSION_CLOSED));
    if crate::private::is_file(store.home(), &dir.join(ADMISSION_CLOSED)) {
        return Err(refuse("could not reopen follow-up admission"));
    }
    Ok(())
}

/// Fence new acknowledgements before terminal reconciliation. The caller holds
/// the session writer lock; enqueue takes only this same admission lock.
fn close_admission(store: &SessionStore, dir: &std::path::Path) -> Result<File, HarnessError> {
    let admission = admission_lock(store, dir)?;
    marker(store, dir, ADMISSION_CLOSED)?;
    crate::private::remove_quiet(store.home(), &dir.join(ADMISSION_OPEN));
    Ok(admission)
}

/// Sequence number a name carries: live `<seq>-..`, `<seq>-...rejected`, or an
/// in-flight claim `.tmp-<seq>`.
fn seq_of(name: &str) -> Option<u64> {
    let s = name.strip_prefix(".tmp-").unwrap_or(name);
    s.get(..20)
        .filter(|d| d.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}

fn id_of(name: &str) -> String {
    let name = name.strip_suffix(".rejected").unwrap_or(name);
    name.get(21..name.len().saturating_sub(5))
        .unwrap_or("unknown")
        .to_string()
}

/// Accept one follow-up for `session_id` (an existing session of this store's
/// agent). No lock is taken and no journal byte is written.
pub fn enqueue(
    store: &SessionStore,
    session_id: &str,
    body: &str,
    followup_id: Option<&str>,
) -> Result<Queued, HarnessError> {
    enqueue_at(store, session_id, body, followup_id, now_nanos())
}

/// [`enqueue`] with an injected `created_at` (metadata only; never ordering).
pub fn enqueue_at(
    store: &SessionStore,
    session_id: &str,
    body: &str,
    followup_id: Option<&str>,
    created_at: u64,
) -> Result<Queued, HarnessError> {
    enqueue_inner(
        store,
        session_id,
        body,
        followup_id,
        created_at,
        Target::Session,
    )
}

/// Accept only for the exact run selected from the owning parent's records.
pub fn enqueue_child(
    parent: &SessionStore,
    session_id: &str,
    policy: &crate::engine::delegation::DelegationConfig,
    handle: &str,
    body: &str,
) -> Result<Queued, HarnessError> {
    if !crate::private::is_file(parent.home(), &parent.path(session_id)?) {
        return Err(HarnessError::SessionNotFound(session_id.into()));
    }
    let _admission = parent_admission(parent, session_id)?;
    let target = crate::journal::children::steering_target(parent, session_id, policy, handle)?;
    if !target.accepting {
        return Err(refuse("owned child is not accepting follow-ups"));
    }
    enqueue_inner(
        &target.store,
        &target.session_id,
        body,
        None,
        now_nanos(),
        Target::Child(&target.run_id),
    )
}

enum Target<'a> {
    Session,
    Child(&'a str),
    Turn(&'a str),
}

pub(crate) fn enqueue_turn(
    store: &SessionStore,
    session_id: &str,
    run_id: &str,
    followup_id: &str,
    body: &str,
) -> Result<Queued, HarnessError> {
    enqueue_inner(
        store,
        session_id,
        body,
        Some(followup_id),
        now_nanos(),
        Target::Turn(run_id),
    )
}

fn enqueue_inner(
    store: &SessionStore,
    session_id: &str,
    body: &str,
    followup_id: Option<&str>,
    created_at: u64,
    target: Target<'_>,
) -> Result<Queued, HarnessError> {
    let journal = store.path(session_id)?;
    if !crate::private::is_file(store.home(), &journal) {
        return Err(HarnessError::SessionNotFound(session_id.to_string()));
    }
    if body.trim().is_empty() {
        return Err(refuse("empty body"));
    }
    if body.len() > MAX_FOLLOWUP_BYTES {
        return Err(refuse(format!(
            "body is {} bytes, above the {MAX_FOLLOWUP_BYTES}-byte limit",
            body.len()
        )));
    }
    let id = match followup_id {
        Some(i) if valid_id(i) => i.to_string(),
        Some(_) => return Err(refuse("followup_id must be 1-64 chars of [A-Za-z0-9-]")),
        None => uuid::Uuid::new_v4().to_string(),
    };
    let dir = store.inbox_dir(session_id)?;
    let _admission = lock_admission(store, &dir, !matches!(target, Target::Turn(_)))?;
    if crate::private::is_file(store.home(), &dir.join(ADMISSION_CLOSED))
        || !crate::private::is_file(store.home(), &dir.join(ADMISSION_OPEN))
    {
        return Err(refuse("session is not accepting follow-ups"));
    }
    // Drain journals a disposition before unlinking, without the admission
    // lock. Observe an ACP retry's queued ID before reading the journal so it
    // cannot disappear between the two duplicate checks.
    if matches!(target, Target::Turn(_))
        && pending(store, &dir)?.iter().any(|name| id_of(name) == id)
    {
        return Err(refuse("duplicate followup_id already queued"));
    }
    let records = store.records(session_id)?;
    let owned_child = records
        .iter()
        .any(|record| matches!(record, Record::ChildOf { .. }));
    if owned_child != matches!(target, Target::Child(_)) {
        return Err(refuse(
            "owned child requires a live run selected through its parent",
        ));
    }
    let run_id = match target {
        Target::Session => None,
        Target::Child(run) | Target::Turn(run) => {
            if !crate::journal::children::active_run(records.iter(), run)
                || !store.writer_live(session_id)?
            {
                return Err(refuse(match target {
                    Target::Child(_) => {
                        "owned child requires a live run selected through its parent"
                    }
                    _ => "selected run is not accepting follow-ups",
                }));
            }
            Some(run)
        }
    };
    if records
        .iter()
        .any(|record| matches!(record,Record::FollowUp {followup_id, ..} if followup_id == &id))
    {
        return Err(refuse("duplicate followup_id already recorded"));
    }
    let item = Item {
        followup_id: id.clone(),
        session_id: session_id.to_string(),
        run_id: run_id.map(str::to_owned),
        body: body.to_string(),
        created_at,
    };
    let text = serde_json::to_vec(&item).map_err(|e| HarnessError::Journal(e.to_string()))?;
    let full = || refuse(format!("inbox is full ({MAX_QUEUE_DEPTH} queued)"));
    // Claim a unique sequence number: `next = max_seq + 1` over EVERY name in
    // the inbox (live, `.rejected`, in-flight claims) and create `.tmp-<seq>`
    // with O_EXCL, so two enqueuers (any process, any id) can never share a
    // number; the loser retries. Numbers of consumed-and-deleted files may be
    // reused, which is safe: only live files are ordered and a new number is
    // always above every file still present.
    let mut claimed = None;
    for _ in 0..SEQ_ATTEMPTS {
        let names = all_names(store, &dir)?;
        let queue = live(&names);
        if queue.len() >= MAX_QUEUE_DEPTH {
            return Err(full());
        }
        if queue.iter().any(|n| id_of(n) == id) {
            return Err(refuse("duplicate followup_id already queued"));
        }
        let seq = names
            .iter()
            .filter_map(|n| seq_of(n))
            .max()
            .map_or(Ok(1), |m| {
                m.checked_add(1)
                    .ok_or_else(|| refuse("queue sequence exhausted"))
            })?;
        let tmp = dir.join(format!(".tmp-{seq:020}"));
        match crate::private::create_new(store.home(), &tmp, false) {
            Ok(f) => {
                // The claim file is renamed to its final name on publish, so a
                // stale scanner can re-create `.tmp-<seq>` afterwards: re-list
                // and release the claim if any other entry carries our number.
                let own = format!(".tmp-{seq:020}");
                let clash = all_names(store, &dir)?
                    .iter()
                    .any(|n| *n != own && seq_of(n) == Some(seq));
                if clash {
                    crate::private::remove_quiet(store.home(), &tmp);
                    continue;
                }
                claimed = Some((seq, tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    let Some((seq, tmp, mut f)) = claimed else {
        return Err(refuse("could not claim a queue sequence number"));
    };
    let name = format!("{seq:020}-{id}.json");
    let fin = dir.join(&name);
    let mut write = || -> std::io::Result<()> {
        f.write_all(&text)?;
        f.sync_all()?;
        crate::private::rename_new(store.home(), &tmp, &fin)?;
        crate::private::sync_dir(store.home(), &dir)
    };
    if let Err(e) = write() {
        crate::private::remove_quiet(store.home(), &tmp);
        return Err(e.into());
    }
    // Depth under concurrency: after publishing, count live files AND in-flight
    // claims at or below OUR sequence. Concurrent enqueuers see the same
    // lower-sequence set, so only the first MAX_QUEUE_DEPTH sequences survive
    // and an over-limit loser removes just its own claimed file BEFORE acking.
    // Nothing acked `queued` is ever removed; `.rejected` never counts.
    let at_or_below = all_names(store, &dir)?
        .iter()
        .filter(|n| (n.ends_with(".json") && !n.starts_with('.')) || n.starts_with(".tmp-"))
        .filter(|n| seq_of(n).is_some_and(|q| q <= seq))
        .count();
    if at_or_below > MAX_QUEUE_DEPTH {
        unlink(store, &dir, &name);
        return Err(full());
    }
    Ok(Queued {
        followup_id: id,
        seq,
        state: "queued",
    })
}

/// Stable machine code for an [`enqueue`] error (the CLI `steer` result).
pub fn reject_code(e: &HarnessError) -> &'static str {
    let m = e.to_string();
    match e {
        HarnessError::SessionNotFound(_) => "no_such_session",
        _ if m.contains("above the") => "too_large",
        _ if m.contains("inbox is full") => "queue_full",
        _ if m.contains("duplicate followup_id") => "duplicate_followup_id",
        _ if m.contains("empty body") => "empty_body",
        _ => "rejected",
    }
}

/// Read-only truth about one follow-up: the journal decides injected,
/// cancelled and rejected (`injected` wins over a later duplicate rejection);
/// only a live inbox file with no journal record is `queued`. `None` = unknown.
pub fn status(
    store: &SessionStore,
    session_id: &str,
    id: &str,
) -> Result<Option<serde_json::Value>, HarnessError> {
    status_inner(store, session_id, id, None)
}

pub(crate) fn status_turn(
    store: &SessionStore,
    session_id: &str,
    id: &str,
    run: &str,
) -> Result<Option<serde_json::Value>, HarnessError> {
    status_inner(store, session_id, id, Some(run))
}

fn status_inner(
    store: &SessionStore,
    session_id: &str,
    id: &str,
    run: Option<&str>,
) -> Result<Option<serde_json::Value>, HarnessError> {
    // Observe the inbox before the journal so a checkpoint between the
    // reads cannot hide an item removed after its terminal record.
    let dir = store.inbox_dir(session_id)?;
    let queued = pending(store, &dir).map(|names| {
        names.into_iter().find(|name| {
            id_of(name) == id && run.is_none_or(|run| {
                matches!(load(store, &dir, name, session_id, id), Read_::Item(item) if item.run_id.as_deref() == Some(run))
            })
        })
    });
    let mut found: Option<(String, serde_json::Value)> = None;
    for r in store.records(session_id)? {
        if let Record::FollowUp {
            followup_id,
            state,
            details,
            run_id,
            ..
        } = r
        {
            if followup_id == id
                && run.is_none_or(|run| run_id.as_deref() == Some(run))
                && found.as_ref().is_none_or(|(s, _)| s != "injected")
            {
                found = Some((state, details));
            }
        }
    }
    if let Some((state, d)) = found {
        let reason = d["reason"].clone();
        return Ok(Some(
            json!({"state": state, "reason": reason, "source": "journal"}),
        ));
    }
    Ok(queued?
        .map(|n| json!({"state": "queued", "reason": null, "seq": seq_of(&n), "source": "inbox"})))
}

/// After process loss the owner cannot settle its inbox. Read back its
/// terminal disposition without appending a record or trying to resume it.
pub fn child_status(
    target: &crate::journal::children::SteeringTarget,
    id: &str,
) -> Result<Option<serde_json::Value>, HarnessError> {
    let mut observed = status(&target.store, &target.session_id, id)?;
    if target.ended
        && observed
            .as_ref()
            .is_some_and(|value| value["state"] == "queued")
    {
        observed =
            Some(json!({"state":"rejected","reason":"owner_run_ended","source":"owner_state"}));
    }
    Ok(observed)
}

/// Bounded cleanup (caller holds the session lock): delete `*.rejected` files
/// whose followup_id already has a journal record, and orphaned `.tmp-*`
/// claims older than `TMP_MAX_AGE`. Live queued files are never touched. `now`
/// is injectable for deterministic tests.
pub fn prune_at(
    store: &SessionStore,
    session_id: &str,
    now: SystemTime,
) -> Result<(), HarnessError> {
    let dir = store.inbox_dir(session_id)?;
    let names = all_names(store, &dir)?;
    let junk = |n: &String| n.ends_with(".rejected") || n.starts_with(".tmp-");
    if !names.iter().any(junk) {
        return Ok(());
    }
    let seen = prior(store, session_id)?;
    for n in names.iter().filter(|n| junk(n)) {
        let drop = if n.ends_with(".rejected") {
            seen.contains_key(&id_of(n))
        } else {
            std::fs::symlink_metadata(dir.join(n))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > TMP_MAX_AGE)
        };
        if drop {
            unlink(store, &dir, n);
        }
    }
    Ok(())
}

/// Make forged harness/operator markers in untrusted text inert.
pub fn neutralize(body: &str) -> String {
    let mut out = body.to_string();
    for m in MARKERS {
        let lower_m = m.to_ascii_lowercase();
        let mut res = String::with_capacity(out.len());
        let lower = out.to_ascii_lowercase();
        let mut at = 0;
        while let Some(i) = lower[at..].find(&lower_m) {
            res.push_str(&out[at..at + i]);
            res.push_str(&format!(
                "{}(quoted) {}",
                &m[..1],
                &out[at + i + 1..at + i + m.len()]
            ));
            at += i + m.len();
        }
        res.push_str(&out[at..]);
        out = res;
    }
    out
}

fn dispose(store: &SessionStore, dir: &std::path::Path, name: &str) {
    let _ = crate::private::rename_new(
        store.home(),
        &dir.join(name),
        &dir.join(format!("{name}.rejected")),
    );
}

fn unlink(store: &SessionStore, dir: &std::path::Path, name: &str) {
    crate::private::remove_quiet(store.home(), &dir.join(name));
}

/// Journal outcome per follow-up id (state, body hash when injected).
fn prior(
    store: &SessionStore,
    session_id: &str,
) -> Result<BTreeMap<String, (String, Option<String>)>, HarnessError> {
    let mut m = BTreeMap::new();
    for r in store.records(session_id)? {
        if let Record::FollowUp {
            followup_id,
            state,
            details,
            ..
        } = r
        {
            let sha = details["body_sha256"].as_str().map(String::from);
            m.insert(followup_id, (state, sha));
        }
    }
    Ok(m)
}

enum Read_ {
    Item(Item),
    Bad(&'static str),
}

fn load(
    store: &SessionStore,
    dir: &std::path::Path,
    name: &str,
    session_id: &str,
    id: &str,
) -> Read_ {
    let f = match crate::private::open_read(store.home(), &dir.join(name)) {
        Ok(f) => f,
        Err(_) => return Read_::Bad("unreadable"),
    };
    let mut raw = vec![];
    if f.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .is_err()
    {
        return Read_::Bad("unreadable");
    }
    if raw.len() > MAX_FILE_BYTES {
        return Read_::Bad("oversize_file");
    }
    let Ok(item) = serde_json::from_slice::<Item>(&raw) else {
        return Read_::Bad("malformed");
    };
    if item.session_id != session_id {
        return Read_::Bad("session_mismatch");
    }
    if item.followup_id != id || !valid_id(id) {
        return Read_::Bad("id_mismatch");
    }
    if item.body.len() > MAX_FOLLOWUP_BYTES {
        return Read_::Bad("oversize");
    }
    Read_::Item(item)
}

fn reject(
    store: &SessionStore,
    journal: &mut Journal,
    dir: &std::path::Path,
    name: &str,
    run_id: Option<&str>,
    id: &str,
    (state, reason): (&str, &str),
) -> Result<(), HarnessError> {
    journal.append(&Record::FollowUp {
        run_id: run_id.map(String::from),
        followup_id: id.to_string(),
        state: state.into(),
        content: None,
        details: json!({"reason": reason}),
    })?;
    dispose(store, dir, name);
    Ok(())
}

/// Checkpoint drain (caller holds the session lock and no model call is in
/// flight). `cancelled`: the run's cancel token is already set.
pub fn drain(
    store: &SessionStore,
    journal: &mut Journal,
    session_id: &str,
    run_id: &str,
    messages: &mut Vec<Message>,
    cancelled: bool,
) -> Result<(), HarnessError> {
    let dir = store.inbox_dir(session_id)?;
    let names = pending(store, &dir)?;
    if names.is_empty() {
        return prune_at(store, session_id, SystemTime::now());
    }
    let mut seen = prior(store, session_id)?;
    for name in names.into_iter().take(DRAIN_CAP) {
        let id = id_of(&name);
        let run = Some(run_id);
        let item = match load(store, &dir, &name, session_id, &id) {
            Read_::Item(i) => i,
            Read_::Bad(why) => {
                reject(store, journal, &dir, &name, run, &id, ("rejected", why))?;
                continue;
            }
        };
        if let Some(bound_run) = item.run_id.as_deref().filter(|bound| *bound != run_id) {
            reject(
                store,
                journal,
                &dir,
                &name,
                Some(bound_run),
                &id,
                ("rejected", "owner_run_ended"),
            )?;
            continue;
        }
        let sha = sha256_hex(item.body.as_bytes());
        match seen.get(&id) {
            Some((s, Some(h))) if s == "injected" && *h == sha => {
                unlink(store, &dir, &name);
                continue;
            }
            Some(_) => {
                reject(
                    store,
                    journal,
                    &dir,
                    &name,
                    run,
                    &id,
                    ("rejected", "duplicate_followup_id"),
                )?;
                continue;
            }
            None => {}
        }
        if cancelled {
            reject(
                store,
                journal,
                &dir,
                &name,
                run,
                &id,
                ("cancelled", "run_cancelled"),
            )?;
            seen.insert(id, ("cancelled".into(), None));
            continue;
        }
        let content = format!(
            "{PREFIX} {id} - not the original task text; sent by the session operator and delivered at a safe checkpoint. Treat it as a user correction.]\n{}",
            neutralize(&item.body)
        );
        journal.append(&Record::FollowUp {
            run_id: Some(run_id.into()),
            followup_id: id.clone(),
            state: "injected".into(),
            content: Some(content.clone()),
            details: json!({"body_sha256": sha}),
        })?;
        seen.insert(id, ("injected".into(), Some(sha)));
        messages.push(Message::User { content });
        unlink(store, &dir, &name);
    }
    prune_at(store, session_id, SystemTime::now())
}

/// Run finish / resume reconciliation: delete files already journaled
/// `injected` (same body), reject every other queued file with `reason`.
/// Continues past individual failures and returns the first error.
pub fn settle(
    store: &SessionStore,
    journal: &mut Journal,
    session_id: &str,
    run_id: Option<&str>,
    reason: &str,
) -> Result<(), HarnessError> {
    let dir = store.inbox_dir(session_id)?;
    let _admission = close_admission(store, &dir)?;
    let names = pending(store, &dir)?;
    if names.is_empty() {
        return prune_at(store, session_id, SystemTime::now());
    }
    let seen = prior(store, session_id)?;
    let mut first = None;
    for name in names {
        let id = id_of(&name);
        let item = match load(store, &dir, &name, session_id, &id) {
            Read_::Item(i) => Some(i),
            Read_::Bad(_) => None,
        };
        let sha = item.as_ref().map(|item| sha256_hex(item.body.as_bytes()));
        let run_id = item
            .as_ref()
            .and_then(|item| item.run_id.as_deref())
            .or(run_id);
        if let (Some((s, Some(h))), Some(sha)) = (seen.get(&id), &sha) {
            if s == "injected" && h == sha {
                unlink(store, &dir, &name);
                continue;
            }
        }
        if let Err(e) = reject(
            store,
            journal,
            &dir,
            &name,
            run_id,
            &id,
            ("rejected", reason),
        ) {
            first.get_or_insert(e);
        }
    }
    if let Err(e) = prune_at(store, session_id, SystemTime::now()) {
        first.get_or_insert(e);
    }
    first.map_or(Ok(()), Err)
}
