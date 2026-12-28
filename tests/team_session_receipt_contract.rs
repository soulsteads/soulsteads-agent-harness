//! Test-only, std-only model for a host-local team session correlation record.
//! IDs and host approvals are synthesized by the test, not authentication.
//! No real Harness journal is opened, no provider, tool, command or worker runs.
//! The tiny fixture event format is not a production schema or migration.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Scope {
    workspace: u64,
    worker: u64,
    generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HostApproval {
    scope: Scope,
    host: u64,
    parent: u64,
    session: u64,
    directory_ref: u64,
    tool_policy_ref: u64,
}
// These are opaque fixture IDs. A real host must separately verify its native
// session identity, parent backlink, working directory and existing tool grants.
// No raw path or tool list supplied by a request becomes a local capability.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Binding {
    approval: HostApproval,
    task: u64,
    goal: u64,
}
impl Binding {
    fn scope(self) -> Scope {
        self.approval.scope
    }
    fn key(self) -> (u64, u64) {
        (self.scope().workspace, self.task)
    }
    fn valid(self) -> bool {
        let a = self.approval;
        [
            a.host,
            a.parent,
            a.session,
            a.directory_ref,
            a.tool_policy_ref,
            self.task,
            self.goal,
        ]
        .iter()
        .all(|id| *id != 0)
            && a.parent != a.session
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Effect {
    Attempted(u64),
    Unknown(u64),
    Confirmed { attempt: u64, receipt: u64 },
    KnownNoEffect { attempt: u64, receipt: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Observation {
    Confirmed(u64),
    KnownNoEffect(u64),
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Event {
    Grant(Scope),
    Revoke(Scope),
    Bind(Binding),
    Attempt(Binding, u64),
    Unknown(Binding, u64),
    Confirm(Binding, u64, u64),
    NoEffect(Binding, u64, u64),
}

impl Event {
    // Fixed-size ASCII-only fixture record; no paths, prompts or credentials.
    fn encode(self) -> String {
        let (kind, scope, fields, attempt, receipt) = match self {
            Self::Grant(s) => ("grant", s, [0; 7], 0, 0),
            Self::Revoke(s) => ("revoke", s, [0; 7], 0, 0),
            Self::Bind(b) => ("bind", b.scope(), Self::fields(b), 0, 0),
            Self::Attempt(b, a) => ("attempt", b.scope(), Self::fields(b), a, 0),
            Self::Unknown(b, a) => ("unknown", b.scope(), Self::fields(b), a, 0),
            Self::Confirm(b, a, r) => ("confirm", b.scope(), Self::fields(b), a, r),
            Self::NoEffect(b, a, r) => ("no_effect", b.scope(), Self::fields(b), a, r),
        };
        format!(
            "{kind} {} {} {} {} {} {} {} {} {} {} {attempt} {receipt}\n",
            scope.workspace,
            scope.worker,
            scope.generation,
            fields[0],
            fields[1],
            fields[2],
            fields[3],
            fields[4],
            fields[5],
            fields[6]
        )
    }
    fn fields(b: Binding) -> [u64; 7] {
        let a = b.approval;
        [
            a.host,
            a.parent,
            a.session,
            a.directory_ref,
            a.tool_policy_ref,
            b.task,
            b.goal,
        ]
    }
    fn parse(line: &str) -> Result<Self> {
        let mut words = line.split(' ');
        let kind = words.next().ok_or("missing event")?;
        let mut v = [0; 12];
        for field in &mut v {
            *field = words
                .next()
                .ok_or("missing field")?
                .parse()
                .map_err(|_| "invalid field")?;
        }
        if words.next().is_some() {
            return Err("extra fixture data");
        }
        let scope = Scope {
            workspace: v[0],
            worker: v[1],
            generation: v[2],
        };
        let b = Binding {
            approval: HostApproval {
                scope,
                host: v[3],
                parent: v[4],
                session: v[5],
                directory_ref: v[6],
                tool_policy_ref: v[7],
            },
            task: v[8],
            goal: v[9],
        };
        let ev = match kind {
            "grant" => Self::Grant(scope),
            "revoke" => Self::Revoke(scope),
            "bind" => Self::Bind(b),
            "attempt" => Self::Attempt(b, v[10]),
            "unknown" => Self::Unknown(b, v[10]),
            "confirm" => Self::Confirm(b, v[10], v[11]),
            "no_effect" => Self::NoEffect(b, v[10], v[11]),
            _ => return Err("unknown fixture event"),
        };
        // Reject noncanonical spellings, unused fields and torn records.
        if ev.encode().strip_suffix('\n') != Some(line) {
            return Err("noncanonical fixture event");
        }
        Ok(ev)
    }
}

#[derive(Clone, Default)]
struct State {
    grants: BTreeMap<(u64, u64), (u64, bool)>,
    bindings: BTreeMap<(u64, u64), Binding>,
    effects: BTreeMap<(u64, u64), Effect>,
}

impl State {
    fn live(&self, s: Scope) -> bool {
        self.grants.get(&(s.workspace, s.worker)) == Some(&(s.generation, true))
    }
    fn exact(&self, b: Binding) -> Result<()> {
        if self.live(b.scope()) && self.bindings.get(&b.key()) == Some(&b) {
            Ok(())
        } else {
            Err("scope or exact native binding refused")
        }
    }
    fn apply(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Grant(s) => {
                let key = (s.workspace, s.worker);
                let previous = self.grants.get(&key).copied().unwrap_or((0, false));
                if s.workspace == 0
                    || s.worker == 0
                    || previous.1
                    || previous.0.checked_add(1) != Some(s.generation)
                {
                    return Err("grant epoch invalid");
                }
                self.grants.insert(key, (s.generation, true));
            }
            Event::Revoke(s) => {
                if !self.live(s) {
                    return Err("stale grant");
                }
                self.grants
                    .insert((s.workspace, s.worker), (s.generation, false));
            }
            Event::Bind(b) => {
                if !self.live(b.scope()) || !b.valid() || self.bindings.contains_key(&b.key()) {
                    return Err("invalid or duplicate binding");
                }
                let a = b.approval;
                for old in self.bindings.values() {
                    let o = old.approval;
                    if old.scope().workspace == b.scope().workspace && old.goal == b.goal {
                        return Err("goal already bound");
                    }
                    if a.host == o.host {
                        // A native session belongs to exactly one task. Parents
                        // can own several children within one workspace only.
                        if a.session == o.session
                            || a.session == o.parent
                            || a.parent == o.session
                            || (a.parent == o.parent && a.scope.workspace != o.scope.workspace)
                        {
                            return Err("native reference already bound");
                        }
                    }
                }
                self.bindings.insert(b.key(), b);
            }
            Event::Attempt(b, attempt) => {
                self.exact(b)?;
                if attempt == 0
                    || self.effects.contains_key(&b.key())
                    || self.effects.iter().any(|(key, prior)| {
                        self.bindings[key].approval.host == b.approval.host
                            && match prior {
                                Effect::Attempted(id) | Effect::Unknown(id) => *id == attempt,
                                Effect::Confirmed { attempt: id, .. }
                                | Effect::KnownNoEffect { attempt: id, .. } => *id == attempt,
                            }
                    })
                {
                    return Err("effect already reserved or settled");
                }
                self.effects.insert(b.key(), Effect::Attempted(attempt));
            }
            Event::Unknown(b, attempt) => {
                // Internal restart/revocation evidence remains recordable even
                // when the initiating grant is no longer active.
                if self.bindings.get(&b.key()) != Some(&b)
                    || self.effects.get(&b.key()) != Some(&Effect::Attempted(attempt))
                {
                    return Err("no exact unacknowledged attempt");
                }
                self.effects.insert(b.key(), Effect::Unknown(attempt));
            }
            Event::Confirm(b, attempt, receipt) | Event::NoEffect(b, attempt, receipt) => {
                self.exact(b)?;
                if receipt == 0
                    || self.effects.iter().any(|(key, prior)| {
                        self.bindings[key].approval.host == b.approval.host
                            && matches!(prior, Effect::Confirmed { receipt: id, .. } | Effect::KnownNoEffect { receipt: id, .. } if *id == receipt)
                    })
                    || !matches!(self.effects.get(&b.key()),
                    Some(Effect::Attempted(a) | Effect::Unknown(a)) if *a == attempt)
                {
                    return Err("receipt does not match an unconfirmed attempt");
                }
                let effect = if matches!(event, Event::Confirm(..)) {
                    Effect::Confirmed { attempt, receipt }
                } else {
                    Effect::KnownNoEffect { attempt, receipt }
                };
                self.effects.insert(b.key(), effect);
            }
        }
        Ok(())
    }
}

const LIMIT: u64 = 64 * 1024;
static SERIAL: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    opened: bool,
}
impl Fixture {
    fn new() -> Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "clock")?
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harness-team-reference-{}-{nonce}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(|_| "private fixture directory")?;
        let fixture = Self {
            root,
            opened: false,
        };
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(fixture.root.join("metadata.events"))
            .map_err(|_| "private fixture file")?
            .sync_all()
            .map_err(|_| "sync fixture")?;
        Ok(fixture)
    }

    fn open(&mut self) -> Result<Ledger<'_>> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.root.join("metadata.events"))
            .map_err(|_| "open fixture")?;
        let mut contents = String::new();
        (&mut file)
            .take(LIMIT + 1)
            .read_to_string(&mut contents)
            .map_err(|_| "read fixture")?;
        if contents.len() as u64 > LIMIT || (!contents.is_empty() && !contents.ends_with('\n')) {
            return Err("incomplete or oversized fixture");
        }
        let mut state = State::default();
        // Split only on LF; `.lines()` silently normalizes CRLF records.
        for line in contents.split_terminator('\n') {
            state.apply(Event::parse(line)?)?;
        }
        let stopped_prior_owner = self.opened;
        self.opened = true;
        // Exclusive &mut borrow ensures at most one live ledger in THIS
        // fixture, not an actual inter-process worker lock or sandbox.
        Ok(Ledger {
            _fixture: self,
            file,
            state,
            bytes: contents.len() as u64,
            stopped_prior_owner,
            poisoned: false,
            limit: LIMIT,
            fail_after_persists: None,
        })
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Ledger<'a> {
    _fixture: &'a mut Fixture,
    file: File,
    state: State,
    bytes: u64,
    stopped_prior_owner: bool,
    poisoned: bool,
    limit: u64,
    // Deterministic fixture-only failure injection; never a product setting.
    fail_after_persists: Option<usize>,
}
impl Ledger<'_> {
    fn recovery_pending(&self) -> bool {
        self.stopped_prior_owner
            && self
                .state
                .effects
                .values()
                .any(|e| matches!(e, Effect::Attempted(_)))
    }
    fn readable(&self) -> Result<()> {
        if self.poisoned {
            return Err("metadata persistence uncertain");
        }
        if self.recovery_pending() {
            return Err("explicit stopped-owner recovery required");
        }
        Ok(())
    }

    fn append(&mut self, event: Event) -> Result<()> {
        self.readable()?;
        self.persist(event)?;
        self.stopped_prior_owner = false;
        Ok(())
    }

    // Internal writer only; recovery holds its stopped-owner proof until every
    // marker commits. Ordinary operations cannot bypass readable().
    fn persist(&mut self, event: Event) -> Result<()> {
        if self.poisoned {
            return Err("fixture writer failed");
        }
        let mut next = self.state.clone();
        next.apply(event)?;
        let line = event.encode();
        if self.bytes + line.len() as u64 > self.limit {
            return Err("fixture ledger full");
        }
        if let Some(remaining) = &mut self.fail_after_persists {
            if *remaining == 0 {
                self.poisoned = true;
                return Err("fixture injected persistence failure");
            }
            *remaining -= 1;
        }
        if self
            .file
            .write_all(line.as_bytes())
            .and_then(|_| self.file.sync_all())
            .is_err()
        {
            self.poisoned = true;
            return Err("metadata persistence uncertain");
        }
        self.bytes += line.len() as u64;
        self.state = next;
        Ok(())
    }

    fn grant(&mut self, workspace: u64, worker: u64) -> Result<Scope> {
        let previous = self
            .state
            .grants
            .get(&(workspace, worker))
            .map_or(0, |g| g.0);
        let s = Scope {
            workspace,
            worker,
            generation: previous.checked_add(1).ok_or("epoch exhausted")?,
        };
        self.append(Event::Grant(s))?;
        Ok(s)
    }
    fn revoke(&mut self, s: Scope) -> Result<()> {
        self.append(Event::Revoke(s))
    }
    fn bind(
        &mut self,
        scope: Scope,
        host_approved: HostApproval,
        task: u64,
        goal: u64,
    ) -> Result<Binding> {
        // This is a typed synthetic operator approval, not authenticating a
        // real host/user or resolving an external path.
        self.readable()?;
        if host_approved.scope != scope || !self.state.live(scope) {
            return Err("host approval does not match verified worker grant");
        }
        let b = Binding {
            approval: host_approved,
            task,
            goal,
        };
        if self.state.bindings.get(&b.key()) != Some(&b) {
            self.append(Event::Bind(b))?;
        }
        Ok(b)
    }
    fn read(&self, b: Binding) -> Result<Option<Effect>> {
        self.readable()?;
        self.state.exact(b)?;
        Ok(self.state.effects.get(&b.key()).copied())
    }
    fn attempt(&mut self, b: Binding, attempt: u64) -> Result<bool> {
        let prior = self.read(b)?;
        if prior.is_some() {
            return Ok(false);
        }
        self.append(Event::Attempt(b, attempt))?;
        Ok(true) // durable before a PURE test counter increment, not a tool
    }
    fn observe(&mut self, b: Binding, attempt: u64, observed: Observation) -> Result<()> {
        if self.read(b)? != Some(Effect::Attempted(attempt)) {
            return Err("no active exact attempt");
        }
        self.append(match observed {
            Observation::Confirmed(id) => Event::Confirm(b, attempt, id),
            Observation::KnownNoEffect(id) => Event::NoEffect(b, attempt, id),
            Observation::Unknown => Event::Unknown(b, attempt),
        })
    }
    fn reconcile(&mut self, b: Binding, attempt: u64, observed: Observation) -> Result<()> {
        if self.read(b)? != Some(Effect::Unknown(attempt)) {
            return Err("not an exact unknown attempt");
        }
        let event = match observed {
            Observation::Confirmed(id) => Event::Confirm(b, attempt, id),
            Observation::KnownNoEffect(id) => Event::NoEffect(b, attempt, id),
            Observation::Unknown => return Err("explicit known evidence required"),
        };
        self.append(event)
    }
    fn recover_stopped_owner(&mut self) -> Result<()> {
        // Only on freshly reopened fixture after prior ledger dropped; cannot
        // reset a live attempt or a new ledger that has already advanced.
        if self.poisoned {
            return Err("metadata persistence uncertain");
        }
        if !self.stopped_prior_owner {
            return Err("prior fixture owner not proven stopped");
        }
        let pending: Vec<_> = self
            .state
            .effects
            .iter()
            .filter_map(|(key, effect)| match effect {
                Effect::Attempted(a) => Some(Event::Unknown(self.state.bindings[key], *a)),
                _ => None,
            })
            .collect();
        let needed = pending.iter().try_fold(self.bytes, |total, event| {
            total
                .checked_add(event.encode().len() as u64)
                .ok_or("fixture ledger full")
        })?;
        // Capacity must fit all pending markers before any is written. An
        // actual/injected I/O failure after one marker leaves the ledger
        // poisoned and the recovery proof pending until a safe reopen.
        if needed > self.limit {
            return Err("fixture ledger full");
        }
        for event in pending {
            self.persist(event)?;
        }
        self.stopped_prior_owner = false;
        Ok(())
    }
}

fn approval(scope: Scope, host: u64, parent: u64, session: u64) -> HostApproval {
    HostApproval {
        scope,
        host,
        parent,
        session,
        directory_ref: 7,
        tool_policy_ref: 8,
    }
}

#[test]
fn two_workspaces_and_workers_have_distinct_exact_host_bindings() {
    let mut fixture = Fixture::new().unwrap();
    let mut l = fixture.open().unwrap();
    let a = l.grant(1, 1).unwrap();
    let b = l.grant(2, 1).unwrap();
    let sibling = l.grant(1, 2).unwrap();
    let x = l.bind(a, approval(a, 10, 20, 21), 1, 2).unwrap();
    let y = l.bind(b, approval(b, 11, 20, 21), 1, 2).unwrap();
    let z = l
        .bind(sibling, approval(sibling, 10, 20, 22), 3, 4)
        .unwrap();
    assert!(l.bind(b, x.approval, 9, 10).is_err());
    assert!(l.bind(b, approval(b, 10, 20, 23), 9, 10).is_err()); // cross-workspace parent
    assert!(l
        .bind(sibling, approval(sibling, 10, 20, 21), 9, 10)
        .is_err()); // child reuse
    assert!(l.bind(a, approval(a, 10, 20, 24), 9, 2).is_err()); // goal reuse
    assert!(l.bind(a, x.approval, 1, 99).is_err());
    assert!(l
        .read(Binding {
            approval: HostApproval {
                scope: sibling,
                ..x.approval
            },
            ..x
        })
        .is_err());
    assert!(l
        .read(Binding {
            approval: HostApproval {
                scope: b,
                ..x.approval
            },
            ..x
        })
        .is_err());
    assert_eq!(l.read(x).unwrap(), None);
    assert_eq!(l.read(y).unwrap(), None);
    assert_eq!(l.read(z).unwrap(), None);
    assert_eq!(l.bind(a, x.approval, 1, 2).unwrap(), x);
}

#[test]
fn exact_parent_child_goal_directory_and_policy_required_on_recovery() {
    let mut fixture = Fixture::new().unwrap();
    let binding;
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        binding = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        assert!(l.attempt(binding, 9).unwrap());
    }
    let mut l = fixture.open().unwrap();
    assert!(l.read(binding).is_err());
    assert!(l.observe(binding, 9, Observation::Confirmed(10)).is_err());
    assert!(l.attempt(binding, 11).is_err());
    l.recover_stopped_owner().unwrap();
    for changed in [
        Binding {
            goal: 99,
            ..binding
        },
        Binding {
            approval: HostApproval {
                host: 99,
                ..binding.approval
            },
            ..binding
        },
        Binding {
            approval: HostApproval {
                parent: 99,
                ..binding.approval
            },
            ..binding
        },
        Binding {
            approval: HostApproval {
                session: 99,
                ..binding.approval
            },
            ..binding
        },
        Binding {
            approval: HostApproval {
                directory_ref: 99,
                ..binding.approval
            },
            ..binding
        },
        Binding {
            approval: HostApproval {
                tool_policy_ref: 99,
                ..binding.approval
            },
            ..binding
        },
    ] {
        assert!(l.read(changed).is_err());
        assert!(l.reconcile(changed, 9, Observation::Confirmed(10)).is_err());
    }
    assert!(l
        .reconcile(binding, 999, Observation::Confirmed(10))
        .is_err());
    assert!(l.reconcile(binding, 9, Observation::Unknown).is_err());
    assert_eq!(l.read(binding).unwrap(), Some(Effect::Unknown(9)));
    l.reconcile(binding, 9, Observation::Confirmed(10)).unwrap();
    assert_eq!(
        l.read(binding).unwrap(),
        Some(Effect::Confirmed {
            attempt: 9,
            receipt: 10
        })
    );
    assert!(!l.attempt(binding, 11).unwrap());
}

#[test]
fn known_effect_and_unknown_effect_are_never_replayed_after_reopen() {
    let mut fixture = Fixture::new().unwrap();
    let (known, lost);
    let mut effects = 0;
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        known = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        lost = l.bind(s, approval(s, 10, 20, 22), 3, 4).unwrap();
        assert!(l.attempt(known, 9).unwrap());
        effects += 1;
        l.observe(known, 9, Observation::Confirmed(10)).unwrap();
        assert!(l.attempt(lost, 11).unwrap());
        effects += 1; // pure counter; ACK never observed
        assert!(l.recover_stopped_owner().is_err());
    }
    {
        let mut l = fixture.open().unwrap();
        l.recover_stopped_owner().unwrap();
        assert_eq!(
            l.read(known).unwrap(),
            Some(Effect::Confirmed {
                attempt: 9,
                receipt: 10
            })
        );
        assert_eq!(l.read(lost).unwrap(), Some(Effect::Unknown(11)));
        assert!(!l.attempt(known, 99).unwrap());
        assert!(!l.attempt(lost, 99).unwrap());
    }
    let mut l = fixture.open().unwrap();
    l.recover_stopped_owner().unwrap();
    assert_eq!(l.read(lost).unwrap(), Some(Effect::Unknown(11)));
    assert!(!l.attempt(lost, 99).unwrap());
    assert_eq!(effects, 2);
}

#[test]
fn unknown_observation_and_explicit_known_no_effect_are_terminal() {
    let mut fixture = Fixture::new().unwrap();
    let mut l = fixture.open().unwrap();
    let s = l.grant(1, 1).unwrap();
    let b = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
    assert!(l.attempt(b, 1).unwrap());
    l.observe(b, 1, Observation::Unknown).unwrap();
    assert!(!l.attempt(b, 2).unwrap());
    l.reconcile(b, 1, Observation::KnownNoEffect(3)).unwrap();
    assert_eq!(
        l.read(b).unwrap(),
        Some(Effect::KnownNoEffect {
            attempt: 1,
            receipt: 3
        })
    );
    assert!(!l.attempt(b, 2).unwrap());
}

#[test]
fn revoked_then_reenrolled_worker_never_inherits_old_task_or_session() {
    let mut fixture = Fixture::new().unwrap();
    let (old, fresh);
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        old = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        assert!(l.attempt(old, 9).unwrap());
        l.revoke(s).unwrap();
        let new = l.grant(1, 1).unwrap();
        assert_eq!(new.generation, s.generation + 1);
        assert!(l.bind(new, old.approval, 3, 4).is_err());
        assert!(l.bind(new, approval(new, 10, 20, 21), 3, 4).is_err());
        assert!(l.bind(new, approval(new, 10, 20, 22), 1, 2).is_err());
        fresh = l.bind(new, approval(new, 10, 20, 22), 3, 4).unwrap();
    }
    let mut l = fixture.open().unwrap();
    l.recover_stopped_owner().unwrap();
    assert!(l.read(old).is_err());
    assert!(l.reconcile(old, 9, Observation::Confirmed(10)).is_err());
    let forged = Binding {
        approval: HostApproval {
            scope: fresh.scope(),
            ..old.approval
        },
        ..old
    };
    assert!(l.read(forged).is_err());
    // Privileged fixture inspecting its own synthetic state, NOT a tenant API.
    assert_eq!(l.state.effects.get(&old.key()), Some(&Effect::Unknown(9)));
    assert_eq!(l.read(fresh).unwrap(), None);
    assert!(l.attempt(fresh, 11).unwrap());
    l.observe(fresh, 11, Observation::Confirmed(12)).unwrap();
}

#[test]
fn committed_effect_is_not_erased_by_revoke_or_reenroll() {
    let mut fixture = Fixture::new().unwrap();
    let old;
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        old = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        assert!(l.attempt(old, 9).unwrap());
        l.observe(old, 9, Observation::Confirmed(10)).unwrap();
        l.revoke(s).unwrap();
        l.grant(1, 1).unwrap();
    }
    let mut l = fixture.open().unwrap();
    l.recover_stopped_owner().unwrap();
    assert!(l.read(old).is_err());
    assert_eq!(
        l.state.effects.get(&old.key()),
        Some(&Effect::Confirmed {
            attempt: 9,
            receipt: 10
        })
    );
}

#[test]
fn native_attempt_and_receipt_ids_cannot_alias_another_task_on_same_host() {
    let mut fixture = Fixture::new().unwrap();
    let mut l = fixture.open().unwrap();
    let a = l.grant(1, 1).unwrap();
    let x = l.bind(a, approval(a, 10, 20, 21), 1, 2).unwrap();
    let y = l.bind(a, approval(a, 10, 20, 22), 3, 4).unwrap();
    assert!(l.attempt(x, 9).unwrap());
    l.observe(x, 9, Observation::Confirmed(10)).unwrap();
    assert!(l.attempt(y, 9).is_err());
    assert!(l.attempt(y, 11).unwrap());
    assert!(l.observe(y, 11, Observation::Confirmed(10)).is_err());
    assert_eq!(l.read(y).unwrap(), Some(Effect::Attempted(11)));
    l.observe(y, 11, Observation::Confirmed(12)).unwrap();
    assert_eq!(
        l.read(x).unwrap(),
        Some(Effect::Confirmed {
            attempt: 9,
            receipt: 10
        })
    );
    assert_eq!(
        l.read(y).unwrap(),
        Some(Effect::Confirmed {
            attempt: 11,
            receipt: 12
        })
    );
}

#[test]
fn recovery_capacity_refusal_writes_no_partial_markers_and_stays_pending() {
    let mut fixture = Fixture::new().unwrap();
    let (first, second);
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        first = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        second = l.bind(s, approval(s, 10, 20, 22), 3, 4).unwrap();
        assert!(l.attempt(first, 9).unwrap());
        assert!(l.attempt(second, 11).unwrap());
    }
    {
        let mut l = fixture.open().unwrap();
        let original_bytes = l.bytes;
        l.limit = original_bytes + Event::Unknown(first, 9).encode().len() as u64;
        assert_eq!(l.recover_stopped_owner(), Err("fixture ledger full"));
        assert_eq!(l.bytes, original_bytes);
        assert!(l.recovery_pending());
        assert!(l.read(first).is_err());
        assert!(l
            .bind(first.scope(), first.approval, first.task, first.goal)
            .is_err());
        assert!(l.observe(second, 11, Observation::Confirmed(12)).is_err());
        assert!(l.attempt(first, 99).is_err());
    }
    let mut l = fixture.open().unwrap();
    l.recover_stopped_owner().unwrap();
    assert_eq!(l.read(first).unwrap(), Some(Effect::Unknown(9)));
    assert_eq!(l.read(second).unwrap(), Some(Effect::Unknown(11)));
    assert!(!l.attempt(first, 99).unwrap());
    assert!(!l.attempt(second, 99).unwrap());
}

#[test]
fn failed_second_recovery_marker_poisoned_until_stopped_reopen() {
    let mut fixture = Fixture::new().unwrap();
    let (first, second);
    {
        let mut l = fixture.open().unwrap();
        let s = l.grant(1, 1).unwrap();
        first = l.bind(s, approval(s, 10, 20, 21), 1, 2).unwrap();
        second = l.bind(s, approval(s, 10, 20, 22), 3, 4).unwrap();
        assert!(l.attempt(first, 9).unwrap());
        assert!(l.attempt(second, 11).unwrap());
    }
    {
        let mut l = fixture.open().unwrap();
        l.fail_after_persists = Some(1);
        assert_eq!(
            l.recover_stopped_owner(),
            Err("fixture injected persistence failure")
        );
        assert!(l.poisoned);
        assert!(l.recovery_pending());
        assert_eq!(l.state.effects[&first.key()], Effect::Unknown(9));
        assert_eq!(l.state.effects[&second.key()], Effect::Attempted(11));
        assert!(l.read(first).is_err());
        assert!(l
            .bind(first.scope(), first.approval, first.task, first.goal)
            .is_err());
        assert!(l.observe(second, 11, Observation::Confirmed(12)).is_err());
        assert!(l.recover_stopped_owner().is_err());
    }
    let mut l = fixture.open().unwrap();
    assert!(l.recovery_pending());
    l.recover_stopped_owner().unwrap();
    assert_eq!(l.read(first).unwrap(), Some(Effect::Unknown(9)));
    assert_eq!(l.read(second).unwrap(), Some(Effect::Unknown(11)));
    assert!(!l.attempt(second, 99).unwrap());
}

#[test]
fn fixture_torn_metadata_fails_closed_without_repair() {
    let mut fixture = Fixture::new().unwrap();
    {
        let mut l = fixture.open().unwrap();
        l.grant(1, 1).unwrap();
    }
    let path = fixture.root.join("metadata.events");
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"torn").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let before = fs::read(&path).unwrap();
    assert!(fixture.open().is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn fixture_requires_canonical_lf_record_endings() {
    let mut fixture = Fixture::new().unwrap();
    let scope;
    {
        let mut ledger = fixture.open().unwrap();
        scope = ledger.grant(1, 1).unwrap();
    }
    let path = fixture.root.join("metadata.events");
    let canonical = fs::read(&path).unwrap();
    assert_eq!(canonical, Event::Grant(scope).encode().as_bytes());
    {
        let ledger = fixture.open().unwrap();
        assert!(ledger.state.live(scope));
    }
    let amended = [canonical.strip_suffix(b"\n").unwrap(), b"\r\n"].concat();
    fs::write(&path, &amended).unwrap();
    assert!(
        fixture.open().is_err(),
        "CRLF must not normalize to canonical LF"
    );
    assert_eq!(fs::read(&path).unwrap(), amended);
    let extra_blank = [canonical.as_slice(), b"\n"].concat();
    fs::write(&path, &extra_blank).unwrap();
    assert!(fixture.open().is_err(), "a blank record is not canonical");
    assert_eq!(fs::read(&path).unwrap(), extra_blank);
}
