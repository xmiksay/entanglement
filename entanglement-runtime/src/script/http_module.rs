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

use rune::alloc::{String as RuneString, Vec as RuneVec};
use rune::runtime::{Bytes, Value, VmResult};
use rune::{vm_try, Any, ContextError, Module};

use super::bridge::{Bridge, Queued};
use super::failure::Error;
use crate::tool_names::HTTP_TOOL;

/// `http::Client` — stateless: every request goes through the `http` tool.
#[derive(Any, Debug, Clone, Copy)]
#[rune(item = ::http)]
struct Client;

/// A request being built; sent by `send()`. It holds the script's own
/// values (Rune-allocated, under the run's memory limit) and copies them
/// out only at `send()`: a builder kept around costs the host nothing.
#[derive(Any)]
#[rune(item = ::http)]
struct RequestBuilder {
    method: &'static str,
    url: RuneString,
    headers: RuneVec<(RuneString, RuneString)>,
    body: Option<Body>,
    /// A builder misuse surfaced at `send()`, where the script handles it.
    error: Option<&'static str>,
}

/// A request body as the script gave it.
enum Body {
    /// A string or `Bytes` value, sent as UTF-8 text.
    Text(Value),
    /// Any value, sent as JSON with `Content-Type: application/json`
    /// unless the script set one.
    Json(Value),
}

impl RequestBuilder {
    fn new(method: &'static str, url: &str) -> VmResult<Self> {
        VmResult::Ok(Self {
            method,
            url: vm_try!(RuneString::try_from(url)),
            headers: RuneVec::new(),
            body: None,
            error: None,
        })
    }

    /// The `http` tool's input. `GET`/`HEAD` take no body: they are graded
    /// as reads, and a body would carry data out under a read's grade.
    fn input(self) -> Result<serde_json::Value, Error> {
        if let Some(e) = self.error {
            return Err(Error::invalid(e));
        }
        let mut headers = serde_json::Map::new();
        for (k, v) in &self.headers {
            headers.insert(k.to_string(), v.as_str().into());
        }
        let body = match self.body {
            Some(_) if matches!(self.method, "GET" | "HEAD") => {
                return Err(Error::invalid(format!(
                    "http: a {} request takes no body — send it with POST/PUT/PATCH",
                    self.method
                )));
            }
            Some(Body::Text(value)) => Some(text(&value)?),
            Some(Body::Json(value)) => {
                let typed = headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-type"));
                if !typed {
                    headers.insert("Content-Type".into(), "application/json".into());
                }
                let json = super::value::to_json(&value)
                    .map_err(|e| e.into_error("http: the json body: "))?;
                Some(json.to_string())
            }
            None => None,
        };
        let mut input = serde_json::json!({ "method": self.method, "url": self.url.as_str() });
        if !headers.is_empty() {
            input["headers"] = headers.into();
        }
        if let Some(body) = body {
            input["body"] = body.into();
        }
        Ok(input)
    }
}

/// A text body's string: a string, or `Bytes` that are UTF-8.
fn text(value: &Value) -> Result<String, Error> {
    super::value::checked(value).map_err(|e| e.into_error("http: the body: "))?;
    if let Ok(s) = value.borrow_ref::<RuneString>() {
        return Ok(s.to_string());
    }
    let bytes = value
        .borrow_ref::<Bytes>()
        .map_err(|_| Error::invalid("http: a body must be a string or bytes"))?;
    String::from_utf8(bytes.as_slice().to_vec())
        .map_err(|_| Error::invalid("http: a request body must be UTF-8 text"))
}

/// A 2xx response's body.
#[derive(Any)]
#[rune(item = ::http)]
struct Response {
    body: String,
}

/// This module's types: serde and Rune's debug form never look inside them
/// (`super::value`) — a builder's body value is reached only at `send()`.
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
            let input = serde_json::json!({ "method": "GET", "url": url });
            send(&b, b.queue(input))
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
                let pair = (
                    vm_try!(RuneString::try_from(key)),
                    vm_try!(RuneString::try_from(value)),
                );
                vm_try!(rb.headers.try_push(pair));
                VmResult::Ok(rb)
            },
        )
        .build_associated::<RequestBuilder>()?;
    module
        .function("body", |mut rb: RequestBuilder, text: Value| {
            rb.body = Some(Body::Text(text));
            rb
        })
        .build_associated::<RequestBuilder>()?;
    module
        .function("body_bytes", |mut rb: RequestBuilder, bytes: Value| {
            rb.body = Some(Body::Text(bytes));
            rb
        })
        .build_associated::<RequestBuilder>()?;
    module
        .function("json", |mut rb: RequestBuilder, value: Value| {
            rb.body = Some(Body::Json(value));
            rb
        })
        .build_associated::<RequestBuilder>()?;
    let b = bridge;
    module
        .function("send", move |rb: RequestBuilder| {
            send(&b, rb.input().and_then(|json| b.queue(json)))
        })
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

/// Send a request through the `http` tool. Its input was copied out when
/// the script made the call and is counted as queued ([`Bridge::queue`])
/// until the call is served.
fn send(
    bridge: &Bridge,
    input: Result<Queued, Error>,
) -> impl std::future::Future<Output = Result<Response, Error>> {
    let bridge = bridge.clone();
    async move {
        let body = bridge.call(HTTP_TOOL, None, input?, None).await?;
        Ok(Response { body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder(method: &'static str) -> RequestBuilder {
        RequestBuilder::new(method, "https://a.io")
            .into_result()
            .unwrap()
    }

    fn string(s: &str) -> Value {
        rune::to_value(s.to_string()).unwrap()
    }

    #[test]
    fn a_json_body_gets_a_content_type_unless_the_script_set_one() {
        let mut rb = builder("POST");
        rb.body = Some(Body::Json(
            rune::to_value(rune::runtime::Object::new()).unwrap(),
        ));
        let input = rb.input().unwrap();
        assert_eq!(input["headers"]["Content-Type"], "application/json");
        assert_eq!(input["body"], "{}");
        let mut rb = builder("POST");
        rb.body = Some(Body::Json(rune::to_value(()).unwrap()));
        let pair = (
            RuneString::try_from("content-type").unwrap(),
            RuneString::try_from("text/x").unwrap(),
        );
        rb.headers.try_push(pair).unwrap();
        let input = rb.input().unwrap();
        assert_eq!(
            input["headers"],
            serde_json::json!({"content-type": "text/x"})
        );
        let input = builder("GET").input().unwrap();
        assert_eq!(
            input,
            serde_json::json!({"method": "GET", "url": "https://a.io"})
        );
    }

    /// #1019: `GET`/`HEAD` grade as reads, so neither may carry a body.
    #[test]
    fn a_get_or_head_body_is_refused_invalid() {
        for method in ["GET", "HEAD"] {
            let mut rb = builder(method);
            rb.body = Some(Body::Text(string("data")));
            let err = rb.input().unwrap_err();
            assert_eq!(err.code(), super::super::failure::Code::Invalid);
            assert!(err.message().contains("takes no body"), "{err:?}");
        }
        let mut rb = builder("POST");
        rb.body = Some(Body::Text(string("data")));
        assert_eq!(rb.input().unwrap()["body"], "data");
    }
}
