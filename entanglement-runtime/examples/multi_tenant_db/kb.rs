//! The `kb::` binding set: typed Rust closures a script calls as
//! `kb::search(q).await` / `kb::note(text).await` / `kb::publish(text).await`,
//! each reaching only the calling session's tenant's rows. Graded at the
//! dispatch seam under its path (`kb::publish`), so a tenant's rules can deny
//! or ask for one function — acme's rules ask for `kb::publish`.

use std::sync::{Arc, PoisonError};

use entanglement_runtime::binding_set::{
    BindingCall, BindingError, BindingFn, BindingSet, BindingSets, BindingType,
};
use entanglement_runtime::capability::Capability;
use serde_json::json;

use super::db::Db;

pub fn kb_bindings(db: Arc<Db>) -> anyhow::Result<BindingSets> {
    let (read_db, note_db, publish_db) = (db.clone(), db.clone(), db);
    let kb = BindingSet::new("kb", "The tenant's knowledge base")
        .function(
            BindingFn::new("search", move |call: BindingCall| {
                let db = read_db.clone();
                async move {
                    let tenant = tenant(&call)?;
                    let query = text_arg(&call, "query");
                    let notes = db.notes.lock().unwrap_or_else(PoisonError::into_inner);
                    let hits: Vec<&str> = notes
                        .iter()
                        .filter(|(t, note)| t == tenant && note.contains(query))
                        .map(|(_, note)| note.as_str())
                        .collect();
                    Ok(json!(hits))
                }
            })
            .param("query", BindingType::String, "text the note must contain")
            .returns(BindingType::List)
            .capabilities(&[Capability::Read])
            .doc("The tenant's notes containing `query`."),
        )
        .function(
            BindingFn::new("note", move |call: BindingCall| {
                let db = note_db.clone();
                async move {
                    let tenant = tenant(&call)?.to_string();
                    let text = text_arg(&call, "text").to_string();
                    let mut notes = db.notes.lock().unwrap_or_else(PoisonError::into_inner);
                    notes.push((tenant, text));
                    Ok(serde_json::Value::Null)
                }
            })
            .param("text", BindingType::String, "the note")
            .returns(BindingType::Null)
            .capabilities(&[Capability::Write])
            .doc("Store a note for the tenant."),
        )
        .function(
            BindingFn::new("publish", move |call: BindingCall| {
                let db = publish_db.clone();
                async move {
                    let tenant = tenant(&call)?.to_string();
                    let text = text_arg(&call, "text").to_string();
                    let reply = format!("published: {text}");
                    let mut published = db.published.lock().unwrap_or_else(PoisonError::into_inner);
                    published.push((tenant, text));
                    Ok(json!(reply))
                }
            })
            .param("text", BindingType::String, "what to publish")
            .returns(BindingType::String)
            .capabilities(&[Capability::Write])
            .doc("Publish a page on the tenant's site."),
        );
    BindingSets::new(vec![kb])
}

/// The calling session's tenant; a session without one reaches no rows.
fn tenant(call: &BindingCall) -> Result<&str, BindingError> {
    call.tenant()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| BindingError::denied("no tenant"))
}

fn text_arg<'a>(call: &'a BindingCall, name: &str) -> &'a str {
    call.arg(name).and_then(|v| v.as_str()).unwrap_or_default()
}
