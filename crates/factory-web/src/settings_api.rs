//! Settings GET/PUT/rollback — delegating to `factory_store::settings`.
//! PUT invalid → 400 + zero rows written (AC1); valid → 200 + audit row.
//! GET shows effective vs pending distinctly (the boot snapshot vs the
//! pending rows, with drift flags).

use factory_store::settings::{self, SettingsError};
use serde_json::{json, Value};

use crate::api::{actor_for, WebState};
use crate::server::{Request, Response};

pub fn get(state: &WebState) -> Response {
    match settings::effective_view(&state.store) {
        Ok(view) => {
            let audit = settings::audit_history(&state.store, 200).unwrap_or_default();
            Response::json(
                200,
                &json!({
                    "categories": [settings::CAT_GLOBAL, settings::CAT_REPO, settings::CAT_PROMPT, settings::CAT_ENV],
                    "editable_repo_knobs": settings::EDITABLE_REPO_KNOBS,
                    "snapshot_applied_at": view.snapshot.as_ref().map(|s| s.applied_at.clone()),
                    "seed": view.seed,
                    "pending": view.pending,
                    "drift": view.drift,
                    "audit": audit,
                    "semantics": {
                        "apply": "pending-restart: the daemon materializes saved values into the container-local baked paths at boot (Q3); nothing applies live",
                        "env": "applies at daemon restart (process env); compose-structural values need a service recreation (operator action)",
                        "rollback": "to the seed revision or any prior audit revision — still pending-restart semantics",
                    },
                }),
            )
        }
        Err(e) => Response::error(500, &e.to_string()),
    }
}

pub fn put(state: &WebState, req: &Request, category: &str, key: &str) -> Response {
    let actor = actor_for(state, req);
    let body: Value = req
        .body_str()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let Some(value) = body.get("value").and_then(|v| v.as_str()) else {
        return Response::error(400, "body must carry a string \"value\"");
    };
    match settings::save(&state.store, category, key, value, &actor) {
        Ok(()) => Response::json(
            200,
            &json!({ "ok": true, "category": category, "key": key, "value": value }),
        ),
        // A failed validation writes nothing (AC1) — the message names the
        // rejection verbatim.
        Err(e @ SettingsError::Validation { .. }) => Response::error(400, &e.to_string()),
        Err(e) => Response::error(500, &e.to_string()),
    }
}

pub fn rollback(state: &WebState, req: &Request, category: &str, key: &str) -> Response {
    let actor = actor_for(state, req);
    let body: Value = req
        .body_str()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let to = match body.get("to").and_then(|v| v.as_str()) {
        Some("seed") => settings::RollbackTo::Seed,
        Some("audit") => match body.get("id").and_then(|v| v.as_i64()) {
            Some(id) => settings::RollbackTo::Audit(id),
            None => return Response::error(400, "audit rollback requires \"id\""),
        },
        _ => return Response::error(400, "\"to\" must be \"seed\" or \"audit\""),
    };
    match settings::rollback(&state.store, category, key, to, &actor) {
        Ok(()) => Response::json(200, &json!({ "ok": true })),
        Err(e @ SettingsError::Validation { .. }) => Response::error(400, &e.to_string()),
        Err(e) => Response::error(500, &e.to_string()),
    }
}
