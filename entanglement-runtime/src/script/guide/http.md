## `http`

`http::get(url).await?` or
`http::Client::new().post(url).header("Accept", "application/json").json(#{q: 1}).send().await?`
resolves to a response whose `.text().await` / `.json().await` read the
body. Methods: `get`, `head`, `post`, `put`, `patch`, `delete`; `.body(text)`
sets a text body, `.json(value)` a JSON one (with `Content-Type:
application/json` unless you set one), and `.body_bytes(bytes)` takes
`Bytes` that must be UTF-8 text — a body is always text. A `GET`/`HEAD`
takes no body.

Each request is graded as `http` with the argument `"{METHOD} {url}"`;
`GET`/`HEAD` grade like the `web_fetch` tool (a network fetch: where a
`web_fetch` asks, so does your `get`, as in a read-only mode), every
other method as a write (so a read-only mode refuses a `post`), and a rule
can allow fetches only: `http(GET https://api.github.com/*)`. Every
redirect hop is graded the same way and stops the request if it would need
approval. Private and loopback addresses are refused.

Credentials are never the script's business: the user maps hosts to headers
or cookies in their own configuration, and the runtime adds them at send
time over https — never visible to the script, never sent to another host
on a redirect. Setting `Authorization`/`Cookie`/`Host`/`X-Forwarded-Host`
yourself, or putting `user@` in the URL, is refused. The first authenticated
call to a host in a session always asks the user; in an unattended session
it is refused (no repeat parks a card) unless an explicit `http(...)`
allow rule permits it.

Deviations from `rune-modules`' `http`: a non-2xx status is an `Err` from
`send()` (its message carries the status and body), so a response has no
`status()`; a response has only `text()` and `json()` — no `bytes()`,
`version()` or `content_length()` (the body is text); `basic_auth`/
`bearer_auth` do not exist; `body(text)` and `json(value)` are added.

```rune
let found = http::Client::new()
    .post("https://api.example.com/search")
    .header("Accept", "application/json")
    .json(#{q: "retry policy"})
    .send()
    .await?
    .json()
    .await?;
found.hits
```
