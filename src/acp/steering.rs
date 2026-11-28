//! Connection-scoped entry to the native follow-up inbox.
use super::{invalid_params, map_harness, not_found, rpc, Shared};
use crate::{followup, journal::SessionStore};
use agent_client_protocol::{self as acp, v1::schema as s};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;

const STATUS_ENTRIES: usize = 64;

// The SDK's generic extension containers are schema types. Register these
// concrete requests so only our two methods participate in dispatch.
#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[serde(transparent)]
#[request(method = "_soulsteads/steer", response = Value)]
pub(super) struct SteerRequest(Value);

#[derive(Clone, Debug, Serialize, Deserialize, acp::JsonRpcRequest)]
#[serde(transparent)]
#[request(method = "_soulsteads/steer-status", response = Value)]
pub(super) struct StatusRequest(Value);

pub(super) fn capability() -> s::Meta {
    s::Meta::from_iter([(
        "soulsteads/steer".into(),
        json!({
            "version": 1, "maxBytes": followup::MAX_FOLLOWUP_BYTES,
            "maxQueued": followup::MAX_QUEUE_DEPTH, "statusEntries": STATUS_ENTRIES,
        }),
    )])
}

#[derive(Default)]
pub(super) struct Corrections(VecDeque<(String, String, String)>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Steer {
    session_id: String,
    run_id: String,
    followup_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Status {
    session_id: String,
    run_id: Option<String>,
    followup_id: Option<String>,
}

fn params<T: DeserializeOwned>(value: Value) -> Result<T, acp::Error> {
    if !value.is_object() {
        return Err(invalid_params("steering parameters must be an object"));
    }
    serde_json::from_value(value).map_err(|_| invalid_params("invalid steering parameters"))
}

fn unknown() -> acp::Error {
    rpc(
        not_found(),
        "unknown session or correction on this connection",
        json!({}),
    )
}

fn inactive() -> acp::Error {
    rpc(
        acp::Error::invalid_request(),
        "the selected turn is not accepting corrections on this connection",
        json!({}),
    )
}

impl Shared {
    fn steering_store(&self) -> Result<SessionStore, acp::Error> {
        if !self.loaded.config.acp.steering {
            return Err(acp::Error::method_not_found());
        }
        self.require_init()?;
        Ok(SessionStore::new(&self.home, &self.loaded.config.agent.id))
    }

    pub(super) fn steer_request(&self, req: SteerRequest) -> Result<Value, acp::Error> {
        self.steer(&self.steering_store()?, params(req.0)?)
    }

    pub(super) fn status_request(&self, req: StatusRequest) -> Result<Value, acp::Error> {
        self.steer_status(&self.steering_store()?, params(req.0)?)
    }

    fn steer(&self, store: &SessionStore, req: Steer) -> Result<Value, acp::Error> {
        if req.text.len() > followup::MAX_FOLLOWUP_BYTES || req.text.trim().is_empty() {
            return Err(invalid_params(
                "correction text must be nonblank and at most 8192 UTF-8 bytes",
            ));
        }
        if req.followup_id.len() != 36
            || !uuid::Uuid::parse_str(&req.followup_id).is_ok_and(|id| {
                id.get_variant() == uuid::Variant::RFC4122
                    && id.get_version() == Some(uuid::Version::Random)
                    && id.to_string() == req.followup_id
            })
        {
            return Err(invalid_params(
                "followupId must be a canonical lowercase v4 UUID",
            ));
        }
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&req.session_id)
            .cloned()
            .ok_or_else(unknown)?;
        let active = session.active.lock().unwrap();
        let accepts = active.as_ref().is_some_and(|turn| {
            !turn.cancel.is_cancelled() && turn.run_id.as_deref() == Some(req.run_id.as_str())
        });
        if !accepts {
            return Err(inactive());
        }
        let queued = followup::enqueue_turn(
            store,
            &req.session_id,
            &req.run_id,
            &req.followup_id,
            &req.text,
        )
        .map_err(|e| {
            rpc(
                acp::Error::invalid_request(),
                "correction was not acknowledged",
                json!({"code": followup::reject_code(&e)}),
            )
        })?;
        let view = json!({
            "sessionId": req.session_id, "runId": req.run_id, "followupId": queued.followup_id,
            "seq": queued.seq, "state": queued.state,
        });
        let mut corrections = self.corrections.lock().unwrap();
        if corrections.0.len() == STATUS_ENTRIES {
            corrections.0.pop_front();
        }
        corrections
            .0
            .push_back((req.session_id, req.run_id, queued.followup_id));
        Ok(view)
    }

    fn steer_status(&self, store: &SessionStore, req: Status) -> Result<Value, acp::Error> {
        let session = self
            .sessions
            .lock()
            .unwrap()
            .get(&req.session_id)
            .cloned()
            .ok_or_else(unknown)?;
        match (req.run_id, req.followup_id) {
            (None, None) => {
                let active = session.active.lock().unwrap();
                let run = active
                    .as_ref()
                    .filter(|turn| !turn.cancel.is_cancelled())
                    .and_then(|turn| turn.run_id.as_deref());
                Ok(match run {
                    Some(run) => {
                        json!({"sessionId": req.session_id, "runId": run, "state": "active"})
                    }
                    None => json!({"sessionId": req.session_id, "state": "idle"}),
                })
            }
            (Some(run), Some(id)) => {
                if !self
                    .corrections
                    .lock()
                    .unwrap()
                    .0
                    .iter()
                    .any(|(sid, rid, fid)| sid == &req.session_id && rid == &run && fid == &id)
                {
                    return Err(unknown());
                }
                let mut view = followup::status_turn(store, &req.session_id, &id, &run)
                    .map_err(|e| map_harness(&e))?
                    .unwrap_or_else(|| json!({"state": "unknown"}));
                view["sessionId"] = json!(req.session_id);
                view["runId"] = json!(run);
                view["followupId"] = json!(id);
                Ok(view)
            }
            _ => Err(invalid_params(
                "provide both runId and followupId, or neither",
            )),
        }
    }
}
