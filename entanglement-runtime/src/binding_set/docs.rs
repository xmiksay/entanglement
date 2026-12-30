//! A binding set as plain data, and its rendering: the signature line
//! (`kb::page_read(path: string).await -> map`) and the `list_skills`
//! section. The same data serves a generated guide skill (#1022).

use super::{BindingParam, BindingSet, BindingType};

/// One set as data.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BindingSetDoc {
    /// Its module path (`kb`).
    pub name: String,
    pub description: String,
    /// Declaration order.
    pub functions: Vec<BindingFnDoc>,
}

/// One function as data.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BindingFnDoc {
    /// Its script path (`kb::page_read`).
    pub path: String,
    pub params: Vec<BindingParam>,
    pub returns: BindingType,
    pub doc: String,
    pub examples: Vec<String>,
    /// Run in the script directly — never graded or parked.
    pub pure: bool,
}

impl BindingFnDoc {
    /// `kb::page_read(path: string, limit: int).await -> map`: every
    /// binding is async, so the call is shown awaited.
    pub fn signature(&self) -> String {
        let params: Vec<String> = self
            .params
            .iter()
            .map(|p| format!("{}: {}", p.name, p.ty.as_str()))
            .collect();
        format!(
            "{}({}).await -> {}",
            self.path,
            params.join(", "),
            self.returns.as_str()
        )
    }
}

pub(super) fn describe(set: &BindingSet) -> BindingSetDoc {
    BindingSetDoc {
        name: set.name.clone(),
        description: set.description.clone(),
        functions: set
            .functions
            .iter()
            .map(|f| BindingFnDoc {
                path: set.path_of(f),
                params: f.params.clone(),
                returns: f.returns,
                doc: f.doc.clone(),
                examples: f.examples.clone(),
                pure: f.pure,
            })
            .collect(),
    }
}

/// The binding part of `list_skills`: each set the session's scripts may
/// call, its description, then every function `bound` keeps (the ones a
/// launch binds) with its signature, doc, parameter notes and examples
/// indented below. Empty when there is none.
pub(crate) fn listing(sets: &[std::sync::Arc<BindingSet>], bound: impl Fn(&str) -> bool) -> String {
    let docs: Vec<BindingSetDoc> = sets
        .iter()
        .map(|s| {
            let mut doc = s.describe();
            doc.functions.retain(|f| bound(&f.path));
            doc
        })
        .filter(|d| !d.functions.is_empty())
        .collect();
    if docs.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\nScript bindings (call <module>::<fn>(...).await from a script run; each call is \
         graded like a tool call unless marked pure; a failure is Err(e) with e.code):",
    );
    for doc in docs {
        if doc.description.is_empty() {
            out.push_str(&format!("\n  {}", doc.name));
        } else {
            out.push_str(&format!("\n  {} — {}", doc.name, doc.description));
        }
        for f in &doc.functions {
            let pure = if f.pure { " (pure)" } else { "" };
            out.push_str(&format!("\n    {}{pure}", f.signature()));
            for line in f.doc.lines() {
                out.push_str(&format!("\n        {line}"));
            }
            for p in f.params.iter().filter(|p| !p.doc.is_empty()) {
                out.push_str(&format!("\n        {}: {}", p.name, p.doc));
            }
            for example in &f.examples {
                out.push_str(&format!("\n        e.g. {example}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding_set::{BindingFn, BindingSets};

    fn kb() -> BindingSet {
        BindingSet::new("kb", "Knowledge-base pages")
            .function(
                BindingFn::new("page_read", |_| async { Ok(serde_json::json!({})) })
                    .param("path", BindingType::String, "the page path")
                    .param("depth", BindingType::Int, "")
                    .returns(BindingType::Map)
                    .doc("Read one page.\nIts markdown and tags.")
                    .example(r#"kb::page_read("/docs", 1).await?"#),
            )
            .function(
                BindingFn::new("slug", |_| async { Ok("x".into()) })
                    .param("title", BindingType::String, "")
                    .returns(BindingType::String)
                    .pure(),
            )
            .function(BindingFn::new("ping", |_| async {
                Ok(serde_json::Value::Null)
            }))
    }

    #[test]
    fn a_signature_renders_typed_params_await_and_return() {
        let doc = kb().describe();
        let sigs: Vec<String> = doc.functions.iter().map(|f| f.signature()).collect();
        assert_eq!(
            sigs,
            [
                "kb::page_read(path: string, depth: int).await -> map",
                "kb::slug(title: string).await -> string",
                "kb::ping().await -> json",
            ]
        );
    }

    #[test]
    fn the_description_is_plain_serializable_data() {
        let doc = kb().describe();
        let json = serde_json::to_value(&doc).unwrap();
        assert_eq!(json["functions"][0]["params"][0]["type"], "string");
        assert_eq!(json["functions"][1]["pure"], true);
        let back: BindingSetDoc = serde_json::from_value(json).unwrap();
        assert_eq!(back, doc);
    }

    #[test]
    fn the_listing_shows_signatures_docs_params_and_examples() {
        let sets = BindingSets::new(vec![kb()]).unwrap();
        assert_eq!(listing(&[], |_| true), "");
        let text = listing(&sets.select(None), |_| true);
        assert!(text.contains("\n  kb — Knowledge-base pages"), "{text}");
        assert!(
            text.contains(
                "\n    kb::page_read(path: string, depth: int).await -> map\n        \
                 Read one page.\n        Its markdown and tags.\n        path: the page path\n        \
                 e.g. kb::page_read(\"/docs\", 1).await?"
            ),
            "{text}"
        );
        assert!(
            text.contains("kb::slug(title: string).await -> string (pure)"),
            "{text}"
        );
    }

    /// A function a launch would skip is not listed; a set left with none
    /// is not either.
    #[test]
    fn the_listing_keeps_only_what_a_launch_binds() {
        let sets = BindingSets::new(vec![kb()]).unwrap();
        let text = listing(&sets.select(None), |p| p != "kb::slug");
        assert!(text.contains("kb::page_read"), "{text}");
        assert!(!text.contains("kb::slug"), "{text}");
        assert_eq!(listing(&sets.select(None), |_| false), "");
    }
}
