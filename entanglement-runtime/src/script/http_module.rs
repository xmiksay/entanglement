//! The `http` module (ADR-0227, #1019): the shape of `rune-modules`' `http`
//! (reqwest's), every request sent through the `http` tool — graded as
//! `http(METHOD url)`, SSRF-guarded, `http_auth` credentials injected at
//! send time, never visible to the script.
//!
//! `http::get(url).await` / `http::Client::new().post(url).header(k, v)
//! .body(text).send().await` resolve to a `Response` whose `text()`/`json()`
//! are async like reqwest's. Deviations from `rune-modules`: a non-2xx
//! status is an `Err` from `send()` (so there is no `status()`), credential
//! setters (`basic_auth`, `bearer_auth`) do not exist, and `body(text)` /
//! `json(value)` are added (`json` sets `Content-Type: application/json`
//! unless the script set one).

use rune::runtime::{Bytes, Value};
use rune::{Any, ContextError, Module};

use super::bridge::Bridge;
use super::failure::Error;
use crate::tool_names::HTTP_TOOL;

/// `http::Client` — stateless: every request goes through the `http` tool.
#[derive(Any, Debug, Clone, Copy)]
#[rune(item = ::http)]
struct Client;

/// A request being built; sent by `send()`.
#[derive(Any, Debug)]
#[rune(item = ::http)]
struct RequestBuilder {
    method: &'static str,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    json: bool,
    /// A builder misuse surfaced at `send()`, where the script handles it.
    error: Option<String>,
}

impl RequestBuilder {
    fn new(method: &'static str, url: &str) -> Self {
        Self {
            method,
            url: url.to_string(),
            headers: Vec::new(),
            body: None,
            json: false,
            error: None,
        }
    }

    /// The `http` tool's input.
    fn input(self) -> Result<serde_json::Value, String> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let mut headers = serde_json::Map::new();
        for (k, v) in self.headers {
            headers.insert(k, v.into());
        }
        let typed = headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"));
        if self.json && !typed {
            headers.insert("Content-Type".into(), "application/json".into());
        }
        let mut input = serde_json::json!({ "method": self.method, "url": self.url });
        if !headers.is_empty() {
            input["headers"] = headers.into();
        }
        if let Some(body) = self.body {
            input["body"] = body.into();
        }
        Ok(input)
    }
}

/// A 2xx response's body.
#[derive(Any, Debug)]
#[rune(item = ::http)]
struct Response {
    body: String,
}

/// This module's types: they hold no script value (`super::value`).
pub(super) fn leaf_types() -> [rune::Hash; 3] {
    use rune::runtime::TypeHash;
    [Client::HASH, RequestBuilder::HASH, Response::HASH]
}

pub(super) fn module(bridge: Bridge) -> Result<Module, ContextError> {
    let mut module = Module::with_crate("http")?;
    module.ty::<Client>()?;
    module.ty::<RequestBuilder>()?;
    module.ty::<Response>()?;

    let b = bridge.clone();
    module
        .function("get", move |url: &str| {
            send(&b, RequestBuilder::new("GET", url))
        })
        .build()?;
    module
        .function("new", || Client)
        .build_associated::<Client>()?;
    macro_rules! verb {
        ($name:literal, $method:literal) => {
            module
                .function($name, |_: &Client, url: &str| {
                    RequestBuilder::new($method, url)
                })
                .build_associated::<Client>()?;
        };
    }
    verb!("get", "GET");
    verb!("post", "POST");
    verb!("put", "PUT");
    verb!("patch", "PATCH");
    verb!("delete", "DELETE");
    verb!("head", "HEAD");

    module
        .function(
            "header",
            |mut rb: RequestBuilder, key: &str, value: &str| {
                rb.headers.push((key.to_string(), value.to_string()));
                rb
            },
        )
        .build_associated::<RequestBuilder>()?;
    module
        .function("body", |mut rb: RequestBuilder, text: &str| {
            rb.body = Some(text.to_string());
            rb
        })
        .build_associated::<RequestBuilder>()?;
    module
        .function("body_bytes", |mut rb: RequestBuilder, bytes: Bytes| {
            match String::from_utf8(bytes.into_vec().into_std()) {
                Ok(text) => rb.body = Some(text),
                Err(_) => rb.error = Some("http: a request body must be UTF-8 text".into()),
            }
            rb
        })
        .build_associated::<RequestBuilder>()?;
    module
        .function("json", |mut rb: RequestBuilder, value: Value| {
            match super::value::to_json(&value) {
                Ok(json) => {
                    rb.body = Some(json.to_string());
                    rb.json = true;
                }
                Err(e) => rb.error = Some(format!("http: json body is {e}")),
            }
            rb
        })
        .build_associated::<RequestBuilder>()?;
    let b = bridge;
    module
        .function("send", move |rb: RequestBuilder| send(&b, rb))
        .build_associated::<RequestBuilder>()?;

    module
        .function("text", |r: Response| async move { Ok::<_, Error>(r.body) })
        .build_associated::<Response>()?;
    module
        .function("json", |r: Response| async move {
            let json: serde_json::Value = serde_json::from_str(&r.body)
                .map_err(|e| Error::invalid(format!("http: the response is not JSON: {e}")))?;
            super::value::from_json(&json).map_err(Error::invalid)
        })
        .build_associated::<Response>()?;
    Ok(module)
}

/// Send `rb` through the `http` tool.
fn send(
    bridge: &Bridge,
    rb: RequestBuilder,
) -> impl std::future::Future<Output = Result<Response, Error>> {
    let input = rb.input().map_err(Error::invalid);
    let bridge = bridge.clone();
    async move {
        let body = bridge.call(HTTP_TOOL, None, input?, None).await?;
        Ok(Response { body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_body_gets_a_content_type_unless_the_script_set_one() {
        let mut rb = RequestBuilder::new("POST", "https://a.io");
        rb.body = Some("{}".into());
        rb.json = true;
        let input = rb.input().unwrap();
        assert_eq!(input["headers"]["Content-Type"], "application/json");
        assert_eq!(input["body"], "{}");
        let mut rb = RequestBuilder::new("POST", "https://a.io");
        rb.json = true;
        rb.headers.push(("content-type".into(), "text/x".into()));
        let input = rb.input().unwrap();
        assert_eq!(
            input["headers"],
            serde_json::json!({"content-type": "text/x"})
        );
        let input = RequestBuilder::new("GET", "https://a.io").input().unwrap();
        assert_eq!(
            input,
            serde_json::json!({"method": "GET", "url": "https://a.io"})
        );
    }
}
